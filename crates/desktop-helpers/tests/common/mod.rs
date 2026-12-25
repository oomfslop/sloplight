#![allow(dead_code)]

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::thread::sleep;
use std::time::Duration;

use tempfile::TempDir;
use wayland_protocols_plasma::dpms::server::org_kde_kwin_dpms::{self, OrgKdeKwinDpms};
use wayland_protocols_plasma::dpms::server::org_kde_kwin_dpms_manager::{
    self, OrgKdeKwinDpmsManager,
};
use wayland_server::backend::{ClientData, GlobalId};
use wayland_server::protocol::wl_output::{self, WlOutput};
use wayland_server::{
    Client, DataInit, Dispatch, Display, DisplayHandle, GlobalDispatch, ListeningSocket, New,
};

pub struct Bus {
    process: Child,
    pub address: String,
}

impl Bus {
    pub fn start() -> Self {
        let mut process = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut address = String::new();
        BufReader::new(process.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        Self {
            process,
            address: address.trim().to_owned(),
        }
    }

    pub fn connect(&self) -> zbus::blocking::Connection {
        zbus::blocking::connection::Builder::address(self.address.as_str())
            .unwrap()
            .build()
            .unwrap()
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// What a client has bound of the only output, HDMI-A-1
#[derive(Default)]
pub struct Outputs {
    pub outputs: Vec<WlOutput>,
    pub powers: Vec<OrgKdeKwinDpms>,
    global: Option<GlobalId>,
}

type Change = Box<dyn FnOnce(&mut Outputs, &DisplayHandle) + Send>;

pub struct Compositor {
    directory: TempDir,
    changes: Sender<Change>,
}

struct Unnamed;
impl ClientData for Unnamed {}

impl Compositor {
    pub fn start() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let socket = ListeningSocket::bind_absolute(directory.path().join("wayland-0")).unwrap();
        let (changes, received) = channel();
        std::thread::spawn(move || serve(&socket, &received));
        Self { directory, changes }
    }

    pub fn get_socket(&self) -> PathBuf {
        self.directory.path().join("wayland-0")
    }

    pub fn change(&self, change: impl FnOnce(&mut Outputs) + Send + 'static) {
        let change = Box::new(|outputs: &mut Outputs, _: &DisplayHandle| change(outputs));
        self.changes.send(change).unwrap();
    }

    pub fn remove_output(&self) {
        let remove = |outputs: &mut Outputs, display: &DisplayHandle| {
            display.remove_global::<Outputs>(outputs.global.take().unwrap());
        };
        self.changes.send(Box::new(remove)).unwrap();
    }
}

fn serve(socket: &ListeningSocket, changes: &Receiver<Change>) {
    let mut display = Display::<Outputs>::new().unwrap();
    let mut handle = display.handle();
    let mut outputs = Outputs {
        global: Some(handle.create_global::<Outputs, WlOutput, _>(4, ())),
        ..Outputs::default()
    };
    handle.create_global::<Outputs, OrgKdeKwinDpmsManager, _>(1, ());
    loop {
        while let Some(stream) = socket.accept().unwrap() {
            handle.insert_client(stream, Arc::new(Unnamed)).unwrap();
        }
        match changes.try_recv() {
            Ok(change) => change(&mut outputs, &handle),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => return,
        }
        display.dispatch_clients(&mut outputs).unwrap();
        display.flush_clients().unwrap();
        sleep(Duration::from_millis(2));
    }
}

impl GlobalDispatch<WlOutput, ()> for Outputs {
    fn bind(
        outputs: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        output: New<WlOutput>,
        _: &(),
        data: &mut DataInit<'_, Self>,
    ) {
        let output = data.init(output, ());
        output.geometry(
            0,
            0,
            600,
            340,
            wl_output::Subpixel::Unknown,
            "maker".into(),
            "model".into(),
            wl_output::Transform::Normal,
        );
        output.mode(wl_output::Mode::Current, 3840, 2160, 120000);
        output.scale(1);
        output.name("HDMI-A-1".into());
        output.done();
        outputs.outputs.push(output);
    }
}

impl GlobalDispatch<OrgKdeKwinDpmsManager, ()> for Outputs {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        manager: New<OrgKdeKwinDpmsManager>,
        _: &(),
        data: &mut DataInit<'_, Self>,
    ) {
        data.init(manager, ());
    }
}

impl Dispatch<OrgKdeKwinDpmsManager, ()> for Outputs {
    fn request(
        outputs: &mut Self,
        _: &Client,
        _: &OrgKdeKwinDpmsManager,
        request: org_kde_kwin_dpms_manager::Request,
        _: &(),
        _: &DisplayHandle,
        data: &mut DataInit<'_, Self>,
    ) {
        if let org_kde_kwin_dpms_manager::Request::Get { id, .. } = request {
            let power = data.init(id, ());
            power.supported(1);
            power.mode(0);
            power.done();
            outputs.powers.push(power);
        }
    }
}

impl Dispatch<OrgKdeKwinDpms, ()> for Outputs {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &OrgKdeKwinDpms,
        request: org_kde_kwin_dpms::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        assert!(
            matches!(request, org_kde_kwin_dpms::Request::Release),
            "observing must not change the power"
        );
    }
}

impl Dispatch<WlOutput, ()> for Outputs {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &WlOutput,
        _: wl_output::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
    }
}
