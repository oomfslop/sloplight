//! Encoding on the capture's thread, for encoders that can't run while it captures

use std::mem;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

use log::{error, info};
use parking_lot::Mutex;

use super::backend::{CaptureEnd, Frame, FrameSink, FreeImage, Image, ImagePool};
use super::capture::is_cursor_shown;
use super::cpp;
use super::encoder::{self, Encoder};
#[cfg(windows)]
use super::recovery;
use super::request::{Demand, Source};
use super::session::{self, Session, SessionInput};
use super::source::{OpenDisplay, Retry, Selector};
use super::stream::{Bootstrap, Stream, get_times};

/// Tells the session's thread that its stream ended when it's dropped
struct Member {
    stream: Stream,
    encoder: Option<(Session, Bootstrap)>,
    _ended: SyncSender<()>,
}

/// To the thread that captures and encodes, while it runs
static MEMBERS: Mutex<Option<SyncSender<Member>>> = Mutex::new(None);

/// Streams until the client is shut down
pub fn run(stream: Stream) {
    let (ended, has_ended) = mpsc::sync_channel(0);
    let mut member = Member {
        stream,
        encoder: None,
        _ended: ended,
    };
    let mut members = MEMBERS.lock();
    if let Some(sender) = members.as_ref() {
        match sender.try_send(member) {
            Ok(()) => {
                drop(members);
                let _ = has_ended.recv();
                return;
            }
            Err(TrySendError::Full(_)) => {
                error!("Shared capture session queue is full or stopped; rejecting the session.");
                return;
            }
            // The thread is about to end
            Err(TrySendError::Disconnected(returned)) => member = returned,
        }
    }
    let (sender, joining) = mpsc::sync_channel(30);
    *members = Some(sender);
    let worker = thread::Builder::new()
        .name("video::capture_sync".into())
        .spawn(move || capture(member, joining));
    drop(members);
    match worker {
        Ok(_) => {
            let _ = has_ended.recv();
        }
        Err(e) => error!("Couldn't start the capture thread: {e}"),
    }
}

fn capture(first: Member, mut joining: Receiver<Member>) {
    cpp::set_thread_priority(false);
    let mut members = vec![first];
    let mut selector = None;
    loop {
        members.extend(joining.try_iter());
        members.retain(|member| !member.stream.client.is_shut_down());
        if members.is_empty() {
            return;
        }
        let Some(encoder) = encoder::get_chosen() else {
            error!("No encoder available for sync encoding");
            break;
        };
        let selector = selector.get_or_insert_with(|| {
            let follows_process = members[0].stream.request.source == Source::ActiveOutput;
            Selector::new(encoder.get_memory(), follows_process)
        });
        let Some(opened) = open(&mut members, &joining, selector) else {
            break;
        };
        #[cfg(windows)]
        let recovery_instance = recovery::begin_capture();
        let mut worker = Worker {
            joining: &mut joining,
            members: &mut members,
            selector,
            encoder,
            pool: ImagePool::default(),
            image: None,
            has_to_reopen: false,
            has_failed: false,
            #[cfg(windows)]
            recovery_instance,
            opened,
        };
        let goes_on = worker.run();
        worker.destroy_encoders();
        if !goes_on {
            break;
        }
    }
    for member in &members {
        member.stream.client.shut_down();
    }
}

/// Waits for the display while there are streams for it
fn open(
    members: &mut Vec<Member>,
    joining: &Receiver<Member>,
    selector: &mut Selector,
) -> Option<OpenDisplay> {
    let mut retry = Retry::default();
    loop {
        members.extend(joining.try_iter());
        members.retain(|member| !member.stream.client.is_shut_down());
        let first = &members.first()?.stream;
        if !first.client.is_target_valid() {
            return None;
        }
        let demand = Demand::combine(std::iter::once(&first.request), None)?;
        if let Some(opened) = selector.open(&demand, retry.is_logged(), true) {
            return Some(opened);
        }
        retry.wait();
    }
}

struct Worker<'a> {
    joining: &'a mut Receiver<Member>,
    members: &'a mut Vec<Member>,
    selector: &'a mut Selector,
    encoder: Encoder,
    pool: ImagePool,
    /// The last one captured, or a placeholder, for encoders that start while nothing changes
    image: Option<Arc<dyn Image>>,
    has_to_reopen: bool,
    has_failed: bool,
    #[cfg(windows)]
    recovery_instance: u64,
    opened: OpenDisplay,
}

impl Worker<'_> {
    /// Captures until the display has to be opened again, false to end
    fn run(&mut self) -> bool {
        let display = self.opened.display.clone();
        let Some(mut image) = display.create_image() else {
            return false;
        };
        if !display.fill_placeholder(&mut *image) {
            return false;
        }
        self.image = Some(image.into());
        loop {
            for index in 0..self.members.len() {
                if !self.start_encoder(index) {
                    return false;
                }
            }
            let end = display.capture(self);
            for member in self.members.iter() {
                let stream = &member.stream;
                stream
                    .client
                    .publish_touch_port(&self.opened, &stream.request.stream, false);
            }
            if self.has_failed {
                return false;
            }
            if self.has_to_reopen {
                return true;
            }
            if end != CaptureEnd::Reinit {
                return false;
            }
            self.destroy_encoders();
            if !display.commit_pending_metadata() {
                return true;
            }
        }
    }

    fn destroy_encoders(&mut self) {
        for member in self.members.iter_mut() {
            if let Some((session, _)) = member.encoder.take() {
                session::destroy(session, self.opened.display.clone(), self.encoder, true);
            }
        }
    }

    fn start_encoder(&mut self, index: usize) -> bool {
        let display = &*self.opened.display;
        let stream = &mut self.members[index].stream;
        let Some(input) = SessionInput::new(display, self.encoder, &stream.request) else {
            return false;
        };
        stream
            .client
            .publish_touch_port(&self.opened, &stream.request.stream, true);
        let hdr_metadata = input.hdr_metadata;
        let client = stream.client.clone();
        let deadline = Instant::now() + Duration::from_secs(5);
        let session = Session::new(
            display,
            self.encoder,
            &stream.request,
            input,
            deadline,
            &|| client.is_shut_down(),
        );
        let Ok(mut session) = session else {
            return false;
        };
        let is_converted = self
            .image
            .as_ref()
            .is_some_and(|image| session.convert(&**image).is_some());
        if !is_converted {
            error!("Could not convert initial image");
            return false;
        }
        session.request_idr();
        stream.set_hdr_mode(hdr_metadata);
        let bootstrap = Bootstrap::new(stream.frame <= 1);
        self.members[index].encoder = Some((session, bootstrap));
        true
    }

    fn pass(&mut self, frame: Option<Frame>) -> ControlFlow<()> {
        #[cfg(windows)]
        if frame.is_some()
            && let Some(output) = self.selector.get_output()
        {
            recovery::observe_frame(output, self.recovery_instance);
        }
        if let Some(frame) = &frame {
            self.image = Some(frame.image.clone());
        }
        loop {
            match self.joining.try_recv() {
                Ok(member) => self.members.push(member),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
            if !self.start_encoder(self.members.len() - 1) {
                self.has_failed = true;
                return ControlFlow::Break(());
            }
        }

        let mut index = 0;
        while index < self.members.len() {
            let goes_on = self.encode(index, frame.as_ref());
            if self.has_to_reopen {
                return ControlFlow::Break(());
            }
            if goes_on {
                index += 1;
                continue;
            }
            let mut member = self.members.remove(index);
            member.stream.client.shut_down();
            if let Some((session, _)) = member.encoder.take() {
                session::destroy(session, self.opened.display.clone(), self.encoder, true);
            }
        }
        // The next image must not be written to this one
        self.image = self.image.take().filter(|_| frame.is_none());
        if self.members.is_empty() {
            return ControlFlow::Break(());
        }
        self.has_to_reopen = self.selector.take_switch();
        if self.has_to_reopen {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }

    /// Encodes the frame, or the last one again, for a stream. False once that ended.
    fn encode(&mut self, index: usize, frame: Option<&Frame>) -> bool {
        let Member {
            stream, encoder, ..
        } = &mut self.members[index];
        let client = stream.client.clone();
        client.publish_touch_port(&self.opened, &stream.request.stream, false);
        let Some((session, bootstrap)) = encoder.as_mut().filter(|_| !client.is_shut_down()) else {
            return false;
        };
        let needs_idr = client.take_idr_request() | mem::take(&mut stream.needs_idr);
        if needs_idr {
            session.request_idr();
        }
        if let Some(kbps) = client.take_bitrate() {
            stream.request.stream.bitrate_kbps = kbps;
            stream.request.client_bitrate_kbps = kbps;
            if session.set_bitrate(kbps) {
                info!("Applied runtime bitrate {kbps} kbps (live, sync)");
            } else {
                info!("Rebuilding encoder to apply runtime bitrate {kbps} kbps (sync)");
                self.has_to_reopen = true;
                return true;
            }
        }

        let mut times = (None, None);
        if let Some(frame) = frame {
            if !frame.is_placeholder && bootstrap.is_placeholder {
                session.request_idr();
            }
            let Some(converted) = session.convert(&*frame.image) else {
                error!("Could not convert image");
                return false;
            };
            if converted.is_repeat {
                if !needs_idr {
                    return true;
                }
            } else {
                times = get_times(frame, &converted);
                if let Some(metadata) = stream.update_rtx_hdr_peak() {
                    session.set_hdr_metadata(&metadata);
                    session.request_idr();
                }
                bootstrap.note_input(frame.is_placeholder);
            }
        }
        if bootstrap.is_skipped() {
            return true;
        }
        if !stream.encode(session, times.0, times.1) {
            return false;
        }
        bootstrap.note_encoded(session);
        true
    }
}

impl FrameSink for Worker<'_> {
    fn has_cursor(&self) -> bool {
        is_cursor_shown()
            && !self
                .members
                .first()
                .is_some_and(|member| member.stream.request.hides_cursor)
    }

    fn pull(&mut self) -> Option<FreeImage> {
        self.pool.take_free().or_else(|| {
            let image = self.opened.display.create_image()?;
            Some(self.pool.add(image))
        })
    }

    fn push(&mut self, frame: Frame) -> ControlFlow<()> {
        self.pass(Some(frame))
    }

    fn report_idle(&mut self) -> ControlFlow<()> {
        self.pass(None)
    }
}
