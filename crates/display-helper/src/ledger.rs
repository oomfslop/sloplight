//! Restore baseline capture and the physical devices it expects

use std::collections::BTreeSet;
use std::thread::sleep;
use std::time::Duration;

use display::types::{Snapshot, is_topology_valid};
use log::{info, warn};

use crate::codec::{
    LayoutRotations, Tier, filter_snapshot_for_save, is_virtual_display_device, normalize_device_id,
};
use crate::ops::Core;

fn get_recovery_order(golden_first: bool) -> [Tier; 3] {
    if golden_first {
        [Tier::Golden, Tier::Current, Tier::Previous]
    } else {
        [Tier::Current, Tier::Previous, Tier::Golden]
    }
}

fn contains_ignore_case<'a>(ids: impl IntoIterator<Item = &'a String>, needle: &str) -> bool {
    ids.into_iter().any(|id| id.eq_ignore_ascii_case(needle))
}

impl Core {
    /// A valid capture without virtual displays and exclusions, with an origin for every device,
    /// and its rotations
    fn capture_filtered(
        &self,
        exclusions: &[String],
        reason: &str,
    ) -> Option<(Snapshot, LayoutRotations)> {
        let snapshot = self.displays.capture_snapshot();
        if !is_topology_valid(&snapshot.topology) {
            warn!("Skipping display snapshot save ({reason}); topology is invalid or empty.");
            return None;
        }
        let filtered =
            match filter_snapshot_for_save(snapshot, &self.displays.enumerate(false), exclusions) {
                Ok(filtered) => filtered,
                Err(rejection) => {
                    warn!("Skipping display snapshot save ({reason}); {rejection}.");
                    return None;
                }
            };
        // Origins come from a separate enumeration that can transiently miss an output
        let ids: BTreeSet<String> = filtered
            .topology
            .iter()
            .flatten()
            .filter(|id| !id.is_empty())
            .cloned()
            .collect();
        if let Some(id) = ids.iter().find(|id| !filtered.origins.contains_key(*id)) {
            warn!(
                "Skipping display snapshot save ({reason}); captured origin missing for topology device: {id}."
            );
            return None;
        }
        let layouts = self.displays.capture_layout_rotations(&ids);
        Some((filtered, layouts))
    }

    pub fn capture_filtered_and_save(
        &self,
        tier: Tier,
        exclusions: &[String],
        reason: &str,
    ) -> bool {
        for attempt in 1..=3 {
            if let Some((snapshot, layouts)) = self.capture_filtered(exclusions, reason)
                && self.storage.save(tier, &snapshot, &layouts)
            {
                if attempt > 1 {
                    info!("Display snapshot save succeeded on retry #{attempt} ({reason}).");
                }
                return true;
            }
            if attempt < 3 {
                info!(
                    "Display snapshot save retry #{} scheduled ({reason}).",
                    attempt + 1
                );
                sleep(Duration::from_millis(50));
            }
        }
        false
    }

    /// Captures first, so a failed capture never destroys the existing baseline chain
    pub fn refresh_current_preserving_previous(&self, exclusions: &[String]) -> bool {
        let mut captured = None;
        for attempt in 1..=3 {
            captured = self.capture_filtered(exclusions, "snapshot-only");
            if captured.is_some() {
                break;
            }
            if attempt < 3 {
                info!(
                    "Current session snapshot capture retry #{} scheduled.",
                    attempt + 1
                );
                sleep(Duration::from_millis(50));
            }
        }
        let Some((snapshot, layouts)) = captured else {
            info!("Refreshed current session snapshot (snapshot-only): false");
            return false;
        };
        if let Some(current) = self.storage.load_with_metadata(Tier::Current)
            && !self
                .storage
                .save(Tier::Previous, &current.snapshot, &current.layout_rotations)
        {
            warn!(
                "Failed to refresh session snapshot history (snapshot-only): current->previous copy failed."
            );
        }
        let replaced = self.storage.save(Tier::Current, &snapshot, &layouts);
        info!("Refreshed current session snapshot (snapshot-only): {replaced}");
        replaced
    }

    fn load_first_baseline(&self, golden_first: bool) -> Option<Snapshot> {
        get_recovery_order(golden_first)
            .into_iter()
            .filter_map(|tier| self.storage.load(tier))
            .find(|snapshot| !snapshot.topology.is_empty())
    }

    /// The live topology plus baseline devices that came back while the virtual target stays
    /// active. Inactive devices count only after an observed disappearance this session;
    /// disabled, excluded and virtual devices stay passive. The saved baseline isn't rewritten.
    pub fn get_topology_with_returned_baseline_devices(
        &self,
        virtual_device_id: &str,
        golden_first: bool,
        exclusions: &[String],
        absent: &mut BTreeSet<String>,
        disabled: &mut BTreeSet<String>,
    ) -> Option<Vec<Vec<String>>> {
        let devices = self.displays.try_enumerate()?;
        let active = self.displays.capture_snapshot().topology;
        let in_topology = |topology: &[Vec<String>], id: &str| {
            topology.iter().any(|group| contains_ignore_case(group, id))
        };
        if virtual_device_id.is_empty()
            || active.is_empty()
            || !in_topology(&active, virtual_device_id)
        {
            return None;
        }
        // Every captured path, the virtual target included, must be enumerated
        let all_enumerated = active.iter().flatten().all(|id| {
            !id.is_empty()
                && devices
                    .iter()
                    .any(|d| d.device_id.eq_ignore_ascii_case(id) && d.info.is_some())
        });
        if !all_enumerated {
            return None;
        }
        let mut has_returned = |id: &str| {
            let normalized = normalize_device_id(id);
            let Some(device) = devices
                .iter()
                .find(|d| !d.device_id.is_empty() && d.device_id.eq_ignore_ascii_case(id))
            else {
                // A disappearance tells a powered-off monitor from a connected disabled one
                if !disabled.contains(&normalized) {
                    absent.insert(normalized);
                }
                return false;
            };
            if is_virtual_display_device(device) {
                absent.remove(&normalized);
                return false;
            }
            if device.info.is_some() {
                absent.remove(&normalized);
                disabled.remove(&normalized);
                return true;
            }
            if absent.contains(&normalized) {
                return true;
            }
            // A connected disabled output is newer intent than the baseline
            disabled.insert(normalized);
            false
        };
        let baseline = self.load_first_baseline(golden_first)?;
        let mut candidate = active.clone();
        let mut added = false;
        for group in &baseline.topology {
            let returned: Vec<String> = group
                .iter()
                .filter(|id| {
                    !id.is_empty()
                        && !id.eq_ignore_ascii_case(virtual_device_id)
                        && !contains_ignore_case(exclusions, id)
                        && has_returned(id)
                })
                .cloned()
                .collect();
            let missing: Vec<String> = returned
                .iter()
                .filter(|id| !in_topology(&active, id))
                .cloned()
                .collect();
            if missing.is_empty() {
                continue;
            }
            match candidate.iter_mut().find(|live| {
                returned
                    .iter()
                    .any(|id| contains_ignore_case(live.iter(), id))
            }) {
                Some(destination) => destination.extend(missing),
                None => candidate.push(returned),
            }
            added = true;
        }
        added.then_some(candidate)
    }

    /// Present physical members of the first retained baseline, connected inactive ones included
    pub fn get_present_physical_baseline_devices(
        &self,
        golden_first: bool,
        exclusions: &[String],
    ) -> Option<BTreeSet<String>> {
        let baseline = self.load_first_baseline(golden_first)?;
        let excluded: BTreeSet<String> = exclusions
            .iter()
            .map(|id| normalize_device_id(id))
            .collect();
        let required: BTreeSet<String> = baseline
            .topology
            .iter()
            .flatten()
            .map(|id| normalize_device_id(id))
            .filter(|id| !id.is_empty() && !excluded.contains(id))
            .collect();
        let devices = self.displays.try_enumerate()?;
        Some(
            devices
                .iter()
                .filter(|d| !is_virtual_display_device(d))
                .map(|d| normalize_device_id(&d.device_id))
                .filter(|id| required.contains(id))
                .collect(),
        )
    }
}
