//! Bluetooth transport seam. With the default `ble` feature this re-exports
//! `oura_link::ble`. Without it (platforms where `btleplug` has no backend, such
//! as FreeBSD), ring commands return an explicit error while offline commands
//! and the dashboard continue to work against a synced `oura.db`.

#[cfg(feature = "ble")]
pub use oura_link::ble::{scan, BleTransport};

#[cfg(not(feature = "ble"))]
pub use stub::{scan, BleTransport};

#[cfg(not(feature = "ble"))]
mod stub {
    use std::time::Duration;

    use oura_link::transport::Transport;
    use oura_link::{Error, Result};
    use tokio::sync::broadcast;

    fn no_ble() -> Error {
        Error::Ble("built without Bluetooth support (the `ble` feature)".into())
    }

    pub struct Discovered {
        pub id: String,
        pub name: String,
        pub rssi: i16,
    }

    pub async fn scan(_name_contains: &str, _timeout: Duration) -> Result<Vec<Discovered>> {
        Err(no_ble())
    }

    /// Never constructed: `connect` always fails.
    #[allow(dead_code)]
    pub struct BleTransport {
        tx: broadcast::Sender<Vec<u8>>,
    }

    impl BleTransport {
        pub async fn connect(
            _name_contains: &str,
            _address: Option<&str>,
            _scan_timeout: Duration,
        ) -> Result<Self> {
            Err(no_ble())
        }

        pub async fn disconnect(&self) -> Result<()> {
            Ok(())
        }
    }

    #[async_trait::async_trait]
    impl Transport for BleTransport {
        async fn write(&self, _data: &[u8]) -> Result<()> {
            Err(no_ble())
        }

        fn subscribe(&self) -> broadcast::Receiver<Vec<u8>> {
            self.tx.subscribe()
        }
    }
}
