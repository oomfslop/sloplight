//! Keeps the displays of a session on while they are streamed. The broker starts it as the
//! session's user, without capabilities. No caller-supplied command, bus destination, cookie, or
//! environment is accepted.

use std::io::{self, IoSlice};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread::{self, sleep};
use std::time::{Duration, Instant};

use async_channel::{Receiver, Sender};
use async_io::{Async, Timer};
use futures_lite::StreamExt;
use futures_lite::future::{or, pending};
use linux_helpers::display_fence;
use linux_helpers::process::{get_arguments, print_error, set_signal_handlers, unblock_signals};
use linux_helpers::protocol::COMPLETION_UNKNOWN;
use nix::sys::signal::{SigHandler, SigSet, Signal};
use nix::sys::signalfd::{SfdFlags, SignalFd};
use rustix::net::{self, RecvFlags, SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
use rustix::process::{getegid, geteuid, getgid, getpid, getppid, getuid};
use rustix::stdio::stdout;
use zbus::address::Transport;
use zbus::address::transport::UnixSocket;
use zbus::{Address, Connection, MatchRule, Message, MessageStream, connection, message};

use crate::dbus::{BUS, Object};

const POWER_SERVICE: &str = "org.kde.Solid.PowerManagement.PolicyAgent";
const POWER_PATH: &str = "/org/kde/Solid/PowerManagement/PolicyAgent";

#[derive(Clone, PartialEq, Eq)]
enum Mode {
    /// Without a power manager a greeter still needs its displays on
    Active { requires_inhibition: bool },
    /// A retained private topology blocks only idle dimming/screen-off. It never changes power
    /// state itself and must not keep an idle host from suspending.
    Retained { requires_inhibition: bool },
    /// Holds the target that the context names, on behalf of the host
    Borrowed { context: String },
}

struct Inhibition {
    owner: String,
    cookie: u32,
}

struct Power {
    mode: Mode,
    bus: Connection,
    inhibition: Option<Inhibition>,
    needs_wake: bool,
    is_lock_held: bool,
    is_published: bool,
    has_failed: bool,
    is_retrying: bool,
    is_release_authorized: bool,
}

enum Event {
    Stop,
    Release,
    InvalidControl,
    Refresh,
    Resume,
    BorrowChanged { new_owner: Option<String> },
}

/// Whether it succeeded, an error if it never ran
fn run_doctor() -> io::Result<bool> {
    let parent = getpid();
    let mut command = Command::new("/usr/bin/kscreen-doctor");
    command
        .arg0("kscreen-doctor")
        .args(["--dpms", "on"])
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // A startup deadline or broker cancellation must not orphan a Wayland client. No shell or
    // intermediary timeout process owns this child.
    // SAFETY: only makes system calls
    unsafe {
        command.pre_exec(move || {
            SigSet::empty().thread_set_mask()?;
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(io::Error::last_os_error());
            }
            if getppid() != Some(parent) {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        })
    };
    let mut child = command.spawn()?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status.success()),
            Ok(None) => sleep(Duration::from_millis(20)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    for _ in 0..25 {
        if !matches!(child.try_wait(), Ok(None)) {
            return Ok(false);
        }
        sleep(Duration::from_millis(10));
    }
    // A task stuck in uninterruptible driver work may not reap promptly. Do not retry and
    // accumulate more children/zombies: fail this lease, releasing its D-Bus ownership. The killed
    // child is reparented for eventual reaping.
    unsafe { libc::_exit(126) }
}

/// A wake that ran and failed keeps the lock with its marker, so that only this process can retry.
/// An error if it didn't run, or if the marker is still there after it worked.
fn wake_displays(is_lock_held: &mut bool) -> io::Result<bool> {
    let Some(lock) = display_fence::get_inherited_lock()? else {
        return run_doctor();
    };
    let is_retry = *is_lock_held;
    if !is_retry && !display_fence::acquire_lock(lock) {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    let result = run_doctor();
    let is_known = match result {
        Ok(is_awake) => is_awake,
        Err(_) => !is_retry,
    };
    *is_lock_held = !is_known || !display_fence::clear_uncertainty(lock);
    if *is_lock_held {
        return match result {
            Ok(true) => Err(io::ErrorKind::Other.into()),
            result => result,
        };
    }
    display_fence::release_lock(lock);
    result
}

async fn get_power_owner(bus: &Connection, timeout_milliseconds: u64) -> Option<String> {
    BUS.call(bus, "GetNameOwner", &POWER_SERVICE, timeout_milliseconds)
        .await
}

fn get_power_manager(owner: &str) -> Object<'_> {
    Object {
        destination: owner,
        path: POWER_PATH,
        interface: POWER_SERVICE,
    }
}

impl Power {
    fn get_reason(&self) -> String {
        match &self.mode {
            Mode::Active { .. } => "Active remote display".to_owned(),
            Mode::Retained { .. } => "Retained remote display".to_owned(),
            Mode::Borrowed { context } => format!("Borrow existing target {context}"),
        }
    }

    fn is_borrow(&self) -> bool {
        matches!(self.mode, Mode::Borrowed { .. })
    }

    fn requires_inhibition(&self) -> bool {
        match self.mode {
            Mode::Active {
                requires_inhibition,
            }
            | Mode::Retained {
                requires_inhibition,
            } => requires_inhibition,
            Mode::Borrowed { .. } => true,
        }
    }

    /// Whether PowerDevil confirmed it
    async fn release(&mut self) -> bool {
        let Some(inhibition) = self.inhibition.take() else {
            return true;
        };
        get_power_manager(&inhibition.owner)
            .call::<()>(&self.bus, "ReleaseInhibition", &inhibition.cookie, 1000)
            .await
            .is_some()
    }

    async fn inhibit(&mut self) -> bool {
        let Some(owner) = get_power_owner(&self.bus, 1500).await else {
            // The Wayland greeter may not run PowerDevil. It still needs a DPMS wake, but must
            // remain reachable without a desktop power-management daemon.
            return !self.requires_inhibition();
        };
        if let Some(inhibition) = &self.inhibition {
            if inhibition.owner == owner {
                return true;
            }
            if self.is_published && self.is_borrow() {
                // Published ownership cannot be renewed across a gap.
                return false;
            }
        }
        // PowerDevil's freedesktop Inhibit API only blocks session interruption (1). Capture also
        // needs ChangeScreenSettings (4) to prevent idle DPMS shutdown.
        let policies: u32 = match self.mode {
            Mode::Retained { .. } => 4,
            _ => 1 | 4,
        };
        // Address the unique owner, so a replacement service cannot receive an old cookie or
        // impersonate a successful acquisition in the same transaction.
        let cookie = get_power_manager(&owner)
            .call::<u32>(
                &self.bus,
                "AddInhibition",
                &(policies, "Vibeshine", self.get_reason()),
                1500,
            )
            .await;
        let Some(cookie) = cookie else {
            return !self.requires_inhibition();
        };
        // Acquire the replacement before releasing the previous owner. Never send the previous
        // service's cookie to the new PowerDevil instance.
        self.release().await;
        self.inhibition = Some(Inhibition { owner, cookie });
        self.needs_wake = matches!(self.mode, Mode::Active { .. });
        true
    }

    async fn has_same_owner(&self) -> bool {
        let owner = get_power_owner(&self.bus, 1000).await;
        owner.is_some() && owner == self.inhibition.as_ref().map(|held| held.owner.clone())
    }

    /// AddInhibition's cookie can precede enforcement and user policy rejection. Require the
    /// unique context's entry in the active list from the same owner.
    async fn is_borrow_enforced(&self) -> bool {
        if !self.has_same_owner().await {
            return false;
        }
        let Some(inhibition) = &self.inhibition else {
            return false;
        };
        let active: Option<Vec<Vec<String>>> = get_power_manager(&inhibition.owner)
            .call(&self.bus, "ListInhibitions", &(), 1000)
            .await;
        let own = ["Vibeshine".to_owned(), self.get_reason()];
        active.is_some_and(|active| active.iter().any(|entry| *entry == own))
            && self.has_same_owner().await
    }

    /// None if the displays are ready, else the time to wait before the next attempt
    async fn prepare(&mut self) -> Option<Duration> {
        let delay = Duration::from_millis(100);
        if !self.inhibit().await || (self.is_borrow() && !self.is_borrow_enforced().await) {
            return Some(delay);
        }
        if self.needs_wake {
            let started = Instant::now();
            match wake_displays(&mut self.is_lock_held) {
                Ok(true) => {}
                // Without a compositor Qt aborts, which can leave a core dump each time. One that
                // hung has already taken its time from the deadline.
                Ok(false) => {
                    let pause = Duration::from_millis(500).saturating_sub(started.elapsed());
                    return Some(pause.max(delay));
                }
                Err(_) => return Some(delay),
            }
        }
        self.needs_wake = false;
        None
    }

    fn report_lost_borrow(&mut self) {
        self.has_failed = true;
        write_byte(b'X');
    }

    /// Resume and PowerDevil restarts can temporarily make the services unavailable. Keep the
    /// lease, and retry while this stream still owns it.
    async fn refresh(&mut self) {
        let is_ready = self.prepare().await.is_none();
        if !is_ready && !self.is_retrying {
            print_error(b"vibeshine-session-broker: retrying display power recovery\n");
        } else if is_ready && self.is_retrying {
            print_error(b"vibeshine-session-broker: display power recovered\n");
        }
        self.is_retrying = !is_ready;
        if self.is_borrow() && !is_ready {
            self.report_lost_borrow();
        }
    }

    /// Whether this ends the program
    async fn handle(&mut self, event: Event) -> bool {
        match event {
            Event::Stop => {
                // A generic signal is not proof that retained host captures have drained.
                if self.is_borrow() && self.is_published {
                    self.has_failed = true;
                    return false;
                }
                true
            }
            Event::Release => {
                self.is_release_authorized = true;
                true
            }
            // Closed/unknown control leaves the native connection owned by the host's duplicate
            // descriptor. Never explicitly release its inhibition here.
            Event::InvalidControl => {
                self.has_failed = true;
                false
            }
            Event::Refresh => {
                self.refresh().await;
                false
            }
            Event::Resume => {
                self.needs_wake |= matches!(self.mode, Mode::Active { .. });
                false
            }
            Event::BorrowChanged { new_owner } => {
                let owner = self.inhibition.as_ref().map(|held| &held.owner);
                let has_lost_owner = new_owner.is_some() && new_owner.as_ref() != owner;
                if self.is_borrow()
                    && self.is_published
                    && (has_lost_owner || !self.is_borrow_enforced().await)
                {
                    self.report_lost_borrow();
                }
                false
            }
        }
    }
}

fn publish_borrow(context: &str, bus: BorrowedFd) -> bool {
    let ready = format!("B2:{context}\n");
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let descriptors = [bus];
    let mut control = SendAncillaryBuffer::new(&mut space);
    control.push(SendAncillaryMessage::ScmRights(&descriptors))
        && net::sendmsg(
            stdout(),
            &[IoSlice::new(ready.as_bytes())],
            &mut control,
            SendFlags::NOSIGNAL,
        ) == Ok(ready.len())
}

fn write_byte(byte: u8) -> bool {
    rustix::io::write(stdout(), &[byte]) == Ok(1)
}

/// The session bus, and for a borrow a second descriptor of its connection. The host keeps that
/// one, so PowerDevil holds the inhibition even when this process is gone.
async fn connect_to_session(is_borrow: bool) -> zbus::Result<(Connection, Option<OwnedFd>)> {
    if !is_borrow {
        return Ok((Connection::session().await?, None));
    }
    let address = Address::session()?;
    let Transport::Unix(transport) = address.transport() else {
        return Err(zbus::Error::Unsupported);
    };
    let UnixSocket::File(path) = transport.path() else {
        return Err(zbus::Error::Unsupported);
    };
    let stream = UnixStream::connect(path)?;
    let duplicate = stream.try_clone()?.into();
    let bus = connection::Builder::async_io_unix_stream(stream)
        .build()
        .await?;
    Ok((bus, Some(duplicate)))
}

async fn subscribe(
    bus: &Connection,
    source: Object<'_>,
    member: &str,
    first_argument: Option<&str>,
) -> zbus::Result<MessageStream> {
    let mut rule = MatchRule::builder()
        .msg_type(message::Type::Signal)
        .sender(source.destination)?
        .path(source.path)?
        .interface(source.interface)?
        .member(member)?;
    if let Some(argument) = first_argument {
        rule = rule.arg(0, argument)?;
    }
    MessageStream::for_match_rule(rule.build(), bus, None).await
}

/// Drains the signals even during a call or a wake: zbus reads nothing else, replies included,
/// while the queue of a stream is full. A full sender must already hold an equivalent event.
fn forward_bus_signals(mut signals: MessageStream, sender: Sender<Event>) -> io::Result<()> {
    thread::Builder::new().spawn(move || {
        zbus::block_on(async {
            while let Some(message) = signals.next().await {
                if let Some(event) = message.ok().as_ref().and_then(read_bus_signal) {
                    let _ = sender.try_send(event);
                }
            }
        });
    })?;
    Ok(())
}

struct Events {
    signals: Async<SignalFd>,
    has_control: bool,
    /// None after a bus has gone
    bus_signals: Option<[Receiver<Event>; 2]>,
    refresh: Timer,
}

fn read_bus_signal(message: &Message) -> Option<Event> {
    let body = message.body();
    match message.header().member()?.as_str() {
        "PrepareForSleep" => (!body.deserialize::<bool>().ok()?).then_some(Event::Resume),
        "NameOwnerChanged" => {
            let (_, _, new_owner): (String, String, String) = body.deserialize().ok()?;
            Some(Event::BorrowChanged {
                new_owner: Some(new_owner),
            })
        }
        _ => Some(Event::BorrowChanged { new_owner: None }),
    }
}

impl Events {
    async fn wait_for_signal(signals: &Async<SignalFd>) -> Event {
        loop {
            if signals.readable().await.is_err()
                || !matches!(signals.get_ref().read_signal(), Ok(None))
            {
                return Event::Stop;
            }
        }
    }

    async fn wait_for_control() -> Event {
        let is_readable = match Async::new_nonblocking(stdout()) {
            Ok(control) => control.readable().await.is_ok(),
            Err(_) => false,
        };
        let mut command = [0];
        let received = net::recv(
            stdout(),
            &mut command,
            RecvFlags::DONTWAIT | RecvFlags::TRUNC,
        );
        if is_readable && received.is_ok_and(|(_, length)| length == 1) && command == *b"R" {
            Event::Release
        } else {
            Event::InvalidControl
        }
    }

    /// A bus that has gone ends the program like a signal
    async fn wait_for_bus(bus_signals: &mut Option<[Receiver<Event>; 2]>) -> Event {
        let Some([owners, others]) = bus_signals else {
            return pending().await;
        };
        match or(owners.recv(), others.recv()).await {
            Ok(event) => event,
            Err(_) => {
                *bus_signals = None;
                Event::Stop
            }
        }
    }

    async fn wait(&mut self) -> Event {
        let control = async {
            if self.has_control {
                Self::wait_for_control().await
            } else {
                pending().await
            }
        };
        let event = or(
            or(Self::wait_for_signal(&self.signals), control),
            or(Self::wait_for_bus(&mut self.bus_signals), async {
                (&mut self.refresh).await;
                Event::Refresh
            }),
        )
        .await;
        self.has_control &= !matches!(event, Event::InvalidControl);
        event
    }
}

async fn subscribe_to_mode(mode: &Mode, bus: &Connection) -> zbus::Result<[Receiver<Event>; 2]> {
    let owner = subscribe(bus, BUS, "NameOwnerChanged", Some(POWER_SERVICE));
    let other = if matches!(mode, Mode::Borrowed { .. }) {
        let properties = Object {
            interface: "org.freedesktop.DBus.Properties",
            ..get_power_manager(POWER_SERVICE)
        };
        subscribe(bus, properties, "PropertiesChanged", Some(POWER_SERVICE)).await?
    } else {
        let login = Object {
            destination: "org.freedesktop.login1",
            path: "/org/freedesktop/login1",
            interface: "org.freedesktop.login1.Manager",
        };
        subscribe(&Connection::system().await?, login, "PrepareForSleep", None).await?
    };
    let (owner_sender, owners) = async_channel::unbounded();
    let (other_sender, others) = async_channel::bounded(1);
    forward_bus_signals(owner.await?, owner_sender)?;
    forward_bus_signals(other, other_sender)?;
    Ok([owners, others])
}

/// Prepares the displays before the deadline, unless the broker cancels it
async fn prepare_before(power: &mut Power, events: &mut Events, deadline: Instant) -> bool {
    let mut pause = Timer::after(Duration::from_millis(1));
    loop {
        let event = or(async { Some(events.wait().await) }, async {
            (&mut pause).await;
            None
        });
        if let Some(event) = event.await {
            if power.handle(event).await {
                return false;
            }
            continue;
        }
        let Some(delay) = power.prepare().await else {
            return true;
        };
        if Instant::now() + delay >= deadline {
            return false;
        }
        pause = Timer::after(delay);
    }
}

async fn hold(mode: Mode, signals: Async<SignalFd>) -> i32 {
    let is_borrow = matches!(mode, Mode::Borrowed { .. });
    let deadline = Instant::now() + Duration::from_secs(if is_borrow { 13 } else { 6 });
    let connection = or(async { Some(connect_to_session(is_borrow).await) }, async {
        Events::wait_for_signal(&signals).await;
        None
    });
    let (bus, duplicate) = match connection.await {
        Some(Ok(connection)) => connection,
        Some(Err(error)) => {
            print_error(
                format!("vibeshine-session-broker: display power bus: {error}\n").as_bytes(),
            );
            return 126;
        }
        None => return 126,
    };
    let bus_signals = subscribe_to_mode(&mode, &bus).await;
    let mut events = Events {
        signals,
        has_control: is_borrow,
        bus_signals: None,
        refresh: Timer::never(),
    };
    let mut power = Power {
        needs_wake: matches!(mode, Mode::Active { .. }),
        is_lock_held: false,
        mode,
        bus,
        inhibition: None,
        is_published: false,
        has_failed: false,
        is_retrying: false,
        is_release_authorized: false,
    };
    if let Ok(bus_signals) = bus_signals {
        events.bus_signals = Some(bus_signals);
        if prepare_before(&mut power, &mut events, deadline).await {
            power.is_published = match (&power.mode, &duplicate) {
                (Mode::Borrowed { context }, Some(bus)) => publish_borrow(context, bus.as_fd()),
                _ => write_byte(b'R'),
            };
        }
    }
    drop(duplicate);
    if power.is_published {
        unsafe { libc::alarm(0) };
        events.refresh = Timer::after(Duration::from_secs(1));
        loop {
            let event = events.wait().await;
            let is_refresh = matches!(event, Event::Refresh);
            if power.handle(event).await {
                break;
            }
            if is_refresh {
                events.refresh.set_after(Duration::from_secs(1));
            }
        }
        if is_borrow && !power.is_release_authorized {
            // Deliberately leave the connection as it is: closing it could shut down the shared
            // transport. The OS closes only this process's descriptor; the host retains the
            // resource.
            unsafe { libc::_exit(COMPLETION_UNKNOWN) }
        }
    } else {
        power.has_failed = true;
    }
    let is_released = power.release().await;
    if power.has_failed || (is_borrow && !is_released) {
        print_error(b"vibeshine-session-broker: display wake/inhibition failed\n");
        return if is_borrow { COMPLETION_UNKNOWN } else { 126 };
    }
    0
}

fn block_termination_signals() -> io::Result<Async<SignalFd>> {
    let mask = SigSet::from_iter([Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP]);
    mask.thread_block()?;
    let signals = SignalFd::with_flags(&mask, SfdFlags::SFD_CLOEXEC | SfdFlags::SFD_NONBLOCK)?;
    Async::new_nonblocking(signals)
}

fn run_mode(mode: Mode) -> i32 {
    let alarm = [Signal::SIGALRM];
    let is_alarm_set =
        set_signal_handlers(&alarm, SigHandler::SigDfl).is_ok() && unblock_signals(&alarm).is_ok();
    let is_borrow = matches!(mode, Mode::Borrowed { .. });
    let has_lock = matches!(display_fence::get_inherited_lock(), Ok(Some(_)));
    if !is_alarm_set || (is_borrow && !has_lock) {
        return 126;
    }
    // Connecting to a bus has no timeout. Bound the entire readiness transaction, including bus
    // authentication, with a process-level deadline. This helper has no privileges; exit also
    // releases its bus holds.
    unsafe { libc::alarm(if is_borrow { 14 } else { 7 }) };
    match block_termination_signals() {
        Ok(signals) => zbus::block_on(hold(mode, signals)),
        Err(_) => 126,
    }
}

pub fn run() -> i32 {
    let has_no_new_privileges = rustix::thread::no_new_privs().is_ok_and(|is_set| is_set);
    if getuid().is_root()
        || geteuid() != getuid()
        || getegid() != getgid()
        || !has_no_new_privileges
    {
        return 126;
    }
    let arguments = get_arguments();
    let arguments: Vec<&[u8]> = arguments
        .iter()
        .skip(1)
        .map(|argument| argument.to_bytes())
        .collect();
    let mode = match arguments[..] {
        [b"inhibit-v2", context] if display_fence::is_valid_context(context) => {
            return run_mode(Mode::Borrowed {
                context: String::from_utf8_lossy(context).into_owned(),
            });
        }
        [b"wake"] => None,
        [b"desktop"] => Some(Mode::Active {
            requires_inhibition: true,
        }),
        [b"greeter"] => Some(Mode::Active {
            requires_inhibition: false,
        }),
        [b"retain"] => Some(Mode::Retained {
            requires_inhibition: true,
        }),
        [b"retain-greeter"] => Some(Mode::Retained {
            requires_inhibition: false,
        }),
        _ => return 126,
    };
    // The controller binds Wayland sessions only. Do not let Qt choose Xwayland (or an offscreen
    // backend) for the DPMS protocol after a desktop resume.
    // SAFETY: there are no other threads yet
    unsafe { std::env::set_var("QT_QPA_PLATFORM", "wayland") };
    match mode {
        Some(mode) => run_mode(mode),
        None if wake_displays(&mut false).unwrap_or(false) && write_byte(b'R') => 0,
        None => 126,
    }
}
