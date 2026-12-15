//! Single-instance D-Bus uniqueness & window activation on `social.waddle.Waddle`.
//!
//! Ensures launching `waddle-linux` a second time raises the existing window
//! instead of opening a duplicate instance racing on `outbox-<key>.json`.

use zbus::{interface, Connection};

const BUS_NAME: &str = crate::APP_ID;
const OBJECT_PATH: &str = "/social/waddle/Waddle";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivationSignal {
    RaiseWindow,
}

struct ActivationService {
    tx: async_channel::Sender<ActivationSignal>,
}

#[interface(name = "social.waddle.Waddle.Activation")]
impl ActivationService {
    async fn activate(&self) {
        let _ = self.tx.send(ActivationSignal::RaiseWindow).await;
    }
}

/// Outcome of trying to claim the `social.waddle.Waddle` D-Bus well-known name.
pub enum InstanceRole {
    /// Primary instance; holds the D-Bus connection alive while running.
    Primary(#[expect(dead_code)] Connection),
    /// Another instance is already running and has been asked to raise its window.
    SecondaryNotified,
    /// No session D-Bus available (e.g. minimal headless container); continue normally.
    NoBus,
}

/// Try to register the single-instance D-Bus service. If another instance owns
/// `social.waddle.Waddle`, invoke `Activate` on it and return `SecondaryNotified`.
pub fn claim_or_activate(tx: async_channel::Sender<ActivationSignal>) -> InstanceRole {
    futures_block_on(async move {
        let Ok(conn) = Connection::session().await else {
            return InstanceRole::NoBus;
        };
        let service = ActivationService { tx };
        if conn.object_server().at(OBJECT_PATH, service).await.is_err() {
            return InstanceRole::NoBus;
        }
        match conn.request_name(BUS_NAME).await {
            Ok(_) => InstanceRole::Primary(conn),
            Err(_) => {
                let _ = conn
                    .call_method(
                        Some(BUS_NAME),
                        OBJECT_PATH,
                        Some("social.waddle.Waddle.Activation"),
                        "Activate",
                        &(),
                    )
                    .await;
                InstanceRole::SecondaryNotified
            }
        }
    })
}

fn futures_block_on<F: std::future::Future>(fut: F) -> F::Output {
    futures_util::pin_mut!(fut);
    let parker = std::thread::current();
    let waker = std::sync::Arc::new(ThreadWaker(parker)).into();
    let mut cx = std::task::Context::from_waker(&waker);
    loop {
        if let std::task::Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
        std::thread::park();
    }
}

struct ThreadWaker(std::thread::Thread);

impl std::task::Wake for ThreadWaker {
    fn wake(self: std::sync::Arc<Self>) {
        self.0.unpark();
    }
}
