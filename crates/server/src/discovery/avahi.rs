use std::thread;

use log::{error, info, warn};
use zbus::blocking::{Connection, MessageIterator, Proxy};
use zbus::message::Type;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Error, MatchRule, Result};

use crate::SERVICE_TYPE;

const AVAHI: &str = "org.freedesktop.Avahi";

/// Avahi withdraws the service when the connection that owns it closes.
pub struct Publication(Connection);

pub fn publish(name: &str, _host_name: &str, port: u16) -> Option<Publication> {
    let connection = match Connection::system() {
        Ok(connection) => connection,
        Err(e) => {
            warn!("Couldn't connect to the system bus for Avahi: {e}");
            return None;
        }
    };
    let publication = Publication(connection.clone());
    let name = name.to_owned();
    thread::Builder::new()
        .name("avahi".into())
        .spawn(move || {
            if let Err(e) = maintain_service(&connection, name, port)
                && !connection.is_closed()
            {
                error!("Couldn't publish the Avahi service: {e}");
            }
        })
        .expect("failed to start the Avahi thread");
    Some(publication)
}

impl Drop for Publication {
    fn drop(&mut self) {
        let _ = self.0.clone().close();
    }
}

fn maintain_service(connection: &Connection, mut name: String, port: u16) -> Result<()> {
    let rule = MatchRule::builder()
        .msg_type(Type::Signal)
        .sender(AVAHI)?
        .member("StateChanged")?
        .build();
    let signals = MessageIterator::for_match_rule(rule, connection, None)?;
    let server = Proxy::new(connection, AVAHI, "/", "org.freedesktop.Avahi.Server")?;
    let path: OwnedObjectPath = server.call("EntryGroupNew", &())?;
    let group = Proxy::new(connection, AVAHI, path, "org.freedesktop.Avahi.EntryGroup")?;

    let add_service = |name: &mut String| -> Result<()> {
        loop {
            group.call::<_, _, ()>("Reset", &())?;
            info!("Adding Avahi service {name}");
            let service = (
                -1i32,
                -1i32,
                0u32,
                &*name,
                SERVICE_TYPE,
                "",
                "",
                port,
                Vec::<Vec<u8>>::new(),
            );
            match group.call::<_, _, ()>("AddService", &service) {
                Err(Error::MethodError(e, ..))
                    if e.as_str() == "org.freedesktop.Avahi.CollisionError" =>
                {
                    *name = server.call("GetAlternativeServiceName", &(&*name,))?;
                }
                result => {
                    result?;
                    return group.call("Commit", &());
                }
            }
        }
    };

    if server.call::<_, _, i32>("GetState", &())? == 2 {
        add_service(&mut name)?;
    }
    for signal in signals {
        let signal = signal?;
        let header = signal.header();
        let (state, reason): (i32, String) = signal.body().deserialize()?;
        if header.path().is_some_and(|path| path == group.path()) {
            match state {
                2 => info!("Avahi service {name} successfully established"),
                3 => {
                    name = server.call("GetAlternativeServiceName", &(&name,))?;
                    info!("Avahi service name collision, renaming to {name}");
                    add_service(&mut name)?;
                }
                4 => return Err(Error::Failure(reason)),
                _ => {}
            }
        } else if header
            .interface()
            .is_some_and(|interface| interface == server.interface())
        {
            match state {
                2 => add_service(&mut name)?,
                1 | 3 => group.call("Reset", &())?,
                _ => {}
            }
        }
    }
    Ok(())
}
