//! The HDR signaling of a connector, and when it needs another encoder

use std::fs::File;
use std::os::fd::AsFd;
use std::sync::{Mutex, PoisonError};

use super::super::HdrMetadata;

/// The parsed HDR_OUTPUT_METADATA of a connector
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct State {
    pub(super) is_present: bool,
    pub(super) eotf: u8,
    pub(super) metadata: HdrMetadata,
}

impl State {
    /// HDR10 only, not traditional gamma or HLG
    pub(super) fn is_hdr(&self) -> bool {
        self.is_present && self.eotf == 2
    }

    pub(super) fn is_sdr(&self) -> bool {
        !self.is_present || self.eotf == 0
    }

    fn parse(blob: &[u8]) -> Option<Self> {
        let (kind, info) = blob.split_first_chunk::<4>()?;
        let info = info.first_chunk::<26>()?;
        // Static metadata type 1
        if u32::from_ne_bytes(*kind) != 0 || info[1] != 0 {
            return None;
        }
        let get = |index: usize| u16::from_ne_bytes([info[2 + index * 2], info[3 + index * 2]]);
        Some(Self {
            is_present: true,
            eotf: info[0],
            metadata: HdrMetadata {
                display_primaries: [[get(0), get(1)], [get(2), get(3)], [get(4), get(5)]],
                white_point: [get(6), get(7)],
                max_display_luminance: get(8),
                min_display_luminance: get(9),
                max_content_light_level: get(10),
                max_frame_average_light_level: get(11),
                max_full_frame_luminance: 0,
            },
        })
    }

    /// None if the metadata is unknown, which isn't evidence of SDR
    pub(super) fn read(card: &File, blob_id: Option<u64>) -> Option<Self> {
        let blob_id = u32::try_from(blob_id?).ok()?;
        if blob_id == 0 {
            return Some(Self::default());
        }
        let mut blob = Vec::new();
        drm_ffi::mode::get_property_blob(card.as_fd(), blob_id, Some(&mut blob)).ok()?;
        Self::parse(&blob)
    }
}

#[derive(Default)]
struct States {
    /// What the encoder was made for, once anything asked
    selected: Option<Option<State>>,
    /// For the next encoder
    pending: Option<State>,
}

/// What the current encoder knows about HDR
#[derive(Default)]
pub(super) struct Generation(Mutex<States>);

impl Generation {
    /// Seeds a new capture that must stay SDR
    pub(super) fn initialize_sdr(&self, state: State) -> bool {
        let mut states = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if states.selected.is_some() || !state.is_sdr() {
            return false;
        }
        states.selected = Some(Some(state));
        true
    }

    pub(super) fn get_selected(&self, card: &File, initial_id: Option<u64>) -> Option<State> {
        let mut states = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        *states
            .selected
            .get_or_insert_with(|| State::read(card, initial_id))
    }

    /// Whether the encoder can go on with the observed metadata
    pub(super) fn refresh(
        &self,
        card: &File,
        initial_id: Option<u64>,
        observed_id: Option<u64>,
        requires_sdr: bool,
    ) -> bool {
        let baseline = self.get_selected(card, initial_id);
        let current = State::read(card, observed_id);
        let mut states = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        states.pending = None;
        if requires_sdr && !current.is_some_and(|state| state.is_sdr()) {
            return false;
        }
        // An unreadable property isn't evidence of a change
        let Some(current) = current else {
            return true;
        };
        // Only HDR metadata reaches the encoder
        let is_same = match baseline {
            Some(baseline) if baseline.is_hdr() || current.is_hdr() => baseline == current,
            _ => !current.is_hdr(),
        };
        if !is_same {
            states.pending = Some(current);
        }
        is_same
    }

    /// Only once every encoder of the previous generation is gone
    pub(super) fn commit_pending(&self) -> bool {
        let mut states = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pending) = states.pending.take() else {
            return false;
        };
        states.selected = Some(Some(pending));
        true
    }
}
