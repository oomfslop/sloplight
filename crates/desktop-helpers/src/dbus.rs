use std::time::Duration;

use async_io::Timer;
use futures_lite::future::or;
use zbus::Connection;
use zbus::export::serde::{Serialize, de::DeserializeOwned};
use zbus::zvariant::{DynamicType, Type};

/// The object of a service, at the unique name of its current owner wherever a replacement must
/// not answer in its place
#[derive(Clone, Copy)]
pub struct Object<'a> {
    pub destination: &'a str,
    pub path: &'a str,
    pub interface: &'a str,
}

pub const BUS: Object = Object {
    destination: "org.freedesktop.DBus",
    path: "/org/freedesktop/DBus",
    interface: "org.freedesktop.DBus",
};

impl Object<'_> {
    /// None if the call fails, takes longer or returns something else
    pub async fn call<Reply: DeserializeOwned + Type>(
        &self,
        bus: &Connection,
        method: &str,
        arguments: &(impl Serialize + DynamicType),
        timeout_milliseconds: u64,
    ) -> Option<Reply> {
        let reply = async {
            bus.call_method(
                Some(self.destination),
                self.path,
                Some(self.interface),
                method,
                arguments,
            )
            .await
            .ok()
        };
        let timeout = async {
            Timer::after(Duration::from_millis(timeout_milliseconds)).await;
            None
        };
        or(reply, timeout).await?.body().deserialize().ok()
    }
}
