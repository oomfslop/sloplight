//! Capture through wlr-screencopy

use std::fs::File;
use std::os::fd::AsFd;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{io, mem};

use gbm::{BufferObjectFlags, Device, Format};
use log::{debug, error, info, trace, warn};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop, event_created_child};
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1::{
    self, ZwpLinuxBufferParamsV1,
};
use wayland_protocols_wlr::screencopy::v1::client::zwlr_screencopy_frame_v1::{
    self, ZwlrScreencopyFrameV1,
};

use super::wayland::{Bound, Client, Compositor, Monitor};
use super::{
    Capture, Config, Display, Frames, Geometry, Info, Status, Surface, SurfaceFrame,
    WaylandDisplay, run_at_rate,
};

#[derive(Clone, Copy)]
pub(super) struct Layout {
    format: u32,
    width: u32,
    height: u32,
}

/// The copy the compositor makes of an output
#[derive(Default)]
pub(super) enum Copy {
    #[default]
    Idle,
    /// The copy, what it needs a buffer for, and that buffer
    Pending(
        ZwlrScreencopyFrameV1,
        Option<Layout>,
        Option<(Surface, Option<WlBuffer>)>,
    ),
    Ready(Surface, u64),
    Failed,
}

impl Copy {
    /// Ends a pending copy, and keeps the surface it was made into
    fn end(&mut self) -> Option<Surface> {
        let Self::Pending(frame, _, buffer) = mem::replace(self, Self::Failed) else {
            return None;
        };
        frame.destroy();
        let (surface, buffer) = buffer?;
        if let Some(buffer) = buffer {
            buffer.destroy();
        }
        Some(surface)
    }
}

/// Lets the compositor copy into new buffers
#[derive(Default)]
pub(super) struct Allocator(Option<Device<File>>, String);

impl Allocator {
    fn create(&mut self, layout: Layout) -> io::Result<Surface> {
        let device = match &mut self.0 {
            Some(device) => device,
            device => {
                let node = File::options()
                    .read(true)
                    .write(true)
                    .open(&self.1)
                    .map_err(|e| {
                        io::Error::new(
                            e.kind(),
                            format!("Failed to open DRM render node: {}: {e}", self.1),
                        )
                    })?;
                device.insert(Device::new(node)?)
            }
        };
        let format = Format::try_from(layout.format).map_err(io::Error::other)?;
        let buffer = device.create_buffer_object::<()>(
            layout.width,
            layout.height,
            format,
            BufferObjectFlags::RENDERING,
        )?;
        let mut surface = Surface {
            width: layout.width,
            height: layout.height,
            fourcc: layout.format,
            modifier: buffer.modifier().into(),
            ..Surface::default()
        };
        surface.planes[0].fd = Some(buffer.fd().map_err(io::Error::other)?);
        surface.planes[0].pitch = buffer.stride();
        Ok(surface)
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for Compositor {
    fn event(
        state: &mut Self,
        proxy: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        queue: &QueueHandle<Self>,
    ) {
        let Copy::Pending(frame, layout, buffer) = &mut state.copy else {
            return;
        };
        if frame != proxy {
            return;
        }
        match event {
            zwlr_screencopy_frame_v1::Event::LinuxDmabuf {
                format,
                width,
                height,
            } => {
                *layout = Some(Layout {
                    format,
                    width,
                    height,
                });
            }
            zwlr_screencopy_frame_v1::Event::Flags { flags } => trace!("Frame flags: {flags:?}"),
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                let (Some(layout), Some(dmabuf)) = (*layout, &state.dmabuf) else {
                    warn!("[wayland] SHM capture not implemented");
                    state.copy.end();
                    return;
                };
                let surface = match state.allocator.create(layout) {
                    Ok(surface) => surface,
                    Err(e) => {
                        error!("[wayland] Failed to create a buffer: {e}");
                        state.copy.end();
                        return;
                    }
                };
                let plane = &surface.planes[0];
                let params = dmabuf.create_params(queue, proxy.clone());
                if let Some(fd) = &plane.fd {
                    let modifier = surface.modifier;
                    params.add(
                        fd.as_fd(),
                        0,
                        plane.offset,
                        plane.pitch,
                        (modifier >> 32) as u32,
                        modifier as u32,
                    );
                }
                params.create(
                    layout.width as i32,
                    layout.height as i32,
                    layout.format,
                    zwp_linux_buffer_params_v1::Flags::empty(),
                );
                *buffer = Some((surface, None));
            }
            zwlr_screencopy_frame_v1::Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let seconds = u64::from(tv_sec_hi) << 32 | u64::from(tv_sec_lo);
                let timestamp_ns = seconds * 1_000_000_000 + u64::from(tv_nsec);
                if let Some(surface) = state.copy.end() {
                    state.copy = Copy::Ready(surface, timestamp_ns);
                }
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                error!("[wayland] Frame capture failed");
                state.copy.end();
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ZwlrScreencopyFrameV1> for Compositor {
    fn event(
        state: &mut Self,
        params: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        created_for: &ZwlrScreencopyFrameV1,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        params.destroy();
        let pending = match &mut state.copy {
            Copy::Pending(frame, _, Some((_, buffer))) if frame == created_for => Some(buffer),
            _ => None,
        };
        match (event, pending) {
            (zwp_linux_buffer_params_v1::Event::Created { buffer: created }, Some(buffer)) => {
                created_for.copy(&created);
                *buffer = Some(created);
            }
            (zwp_linux_buffer_params_v1::Event::Created { buffer }, None) => buffer.destroy(),
            (zwp_linux_buffer_params_v1::Event::Failed, Some(_)) => {
                error!("[wayland] Failed to create buffer from params");
                state.copy.end();
            }
            _ => {}
        }
    }

    event_created_child!(Compositor, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
    ]);
}

delegate_noop!(Compositor: ignore WlBuffer);

struct Wlr {
    client: Mutex<Client<Compositor>>,
    output: usize,
    geometry: Geometry,
    interval: Duration,
}

impl Wlr {
    fn capture(&self, client: &mut Client<Compositor>, frames: &Frames) -> Status {
        let deadline = Instant::now() + Duration::from_secs(1);
        client.state.copy.end();
        let Some(manager) = &client.state.screencopy_manager else {
            return Status::Error;
        };
        let frame = manager.capture_output(
            frames.has_cursor().into(),
            &client.state.outputs[self.output],
            &client.queue.handle(),
            (),
        );
        client.state.copy = Copy::Pending(frame, None, None);
        while let Copy::Pending(..) = client.state.copy {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Status::Timeout;
            }
            if let Err(e) = client.dispatch(Some(remaining)) {
                error!("[wlgrab] Lost the Wayland connection: {e}");
                return Status::Reinit;
            }
        }
        let Copy::Ready(surface, timestamp_ns) = mem::take(&mut client.state.copy) else {
            return Status::Reinit;
        };
        if (surface.width as i32, surface.height as i32)
            != (self.geometry.width, self.geometry.height)
        {
            return Status::Reinit;
        }
        if !frames.pull() {
            return Status::Interrupted;
        }
        frames.fill_surface(SurfaceFrame {
            surface,
            timestamp_ns,
            ..SurfaceFrame::default()
        })
    }
}

impl Capture for Wlr {
    fn run(&self, frames: &Frames) -> Status {
        let mut client = self.client.lock().unwrap_or_else(PoisonError::into_inner);
        run_at_rate(self.interval, frames, || self.capture(&mut client, frames))
    }
}

fn get_missing_interface(compositor: &Compositor) -> Option<&'static str> {
    if compositor.output_manager.is_none() {
        Some("xdg_output")
    } else if compositor.screencopy_manager.is_none() {
        Some("wlr-export-dmabuf")
    } else {
        None
    }
}

pub(super) fn get_names(bound: Option<&Bound>) -> Vec<String> {
    let Some(mut client) = Client::open_session(bound) else {
        return Vec::new();
    };
    if let Some(interface) = get_missing_interface(&client.state) {
        warn!("[wlgrab] Missing Wayland wire for {interface}");
        return Vec::new();
    }
    if let Err(e) = client.find_monitors(bound) {
        error!("[wlgrab] Couldn't get the outputs: {e}");
        return Vec::new();
    }
    info!("[wlgrab] -------- Start of Wayland monitor list --------");
    let names = (client.state.monitors.into_iter().enumerate())
        .map(
            |(
                id,
                Monitor {
                    name, description, ..
                },
            )| {
                info!("[wlgrab] Monitor {id} is {name}: {description}");
                if name.is_empty() {
                    id.to_string()
                } else {
                    name
                }
            },
        )
        .collect();
    info!("[wlgrab] --------- End of Wayland monitor list ---------");
    names
}

pub(super) fn open(config: &Config) -> Option<Display> {
    let interval = config.get_interval()?;
    config.log_rate("wlgrab");
    let mut client = Client::open_session(None)?;
    if let Some(interface) = get_missing_interface(&client.state) {
        error!("[wlgrab] Missing Wayland wire for {interface}");
        return None;
    }
    if let Err(e) = client.find_monitors(None) {
        error!("[wlgrab] Couldn't get the outputs: {e}");
        return None;
    }
    client.state.allocator = Allocator(None, config.render_device.clone());

    let monitors = &client.state.monitors;
    let name = &config.display_name;
    // Names are stable across hotplugs; old configurations have the index
    let output = (monitors
        .iter()
        .position(|monitor| !name.is_empty() && monitor.name == *name))
    .or_else(|| name.parse().ok().filter(|&id| id < monitors.len()))
    .unwrap_or(0);
    let Some(monitor) = monitors.get(output) else {
        error!("[wlgrab] There are no Wayland outputs");
        return None;
    };
    let get_max = |get: fn(&Monitor) -> i32| monitors.iter().map(get).max().unwrap_or(0).max(0);
    let geometry = Geometry {
        offset_x: monitor.x,
        offset_y: monitor.y,
        width: monitor.width,
        height: monitor.height,
        logical_width: monitor.logical_width,
        logical_height: monitor.logical_height,
        env_width: get_max(|monitor| monitor.x + monitor.width),
        env_height: get_max(|monitor| monitor.y + monitor.height),
        env_logical_width: get_max(|monitor| monitor.x + monitor.logical_width),
        env_logical_height: get_max(|monitor| monitor.y + monitor.logical_height),
    };
    info!(
        "[wlgrab] Selected monitor [{}] for streaming",
        monitor.description
    );
    debug!("[wlgrab] {geometry:?}");
    Some(Display {
        info: Info {
            geometry,
            wayland_display: WaylandDisplay(client.connection.backend().display_ptr().cast()),
            ..Info::default()
        },
        source: Box::new(Wlr {
            client: Mutex::new(client),
            output,
            geometry,
            interval,
        }),
    })
}
