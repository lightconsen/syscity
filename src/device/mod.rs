//! Device bridge facade; core types and trait live in `syscity-computer`.
// INVARIANTS-NONE: bridge facade and root device tools; no local persistent state.

pub mod events {
    pub use syscity_computer::device::events::*;
}

pub use syscity_computer::device::*;

mod tools;
pub(crate) use tools::NO_BRIDGE_MSG;
pub use tools::{
    DeviceCameraTool, DeviceGeolocateTool, DeviceHapticTool, DeviceNotifyTool, DeviceOpenUrlTool,
    DevicePickFileTool, DeviceShortcutInboxTool, DeviceShortcutResultsTool, DeviceShortcutRunTool,
};

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;

    pub(crate) struct MockDeviceBridge {
        pub(crate) response: serde_json::Value,
        pub(crate) log: Mutex<Vec<(String, serde_json::Value)>>,
    }

    impl MockDeviceBridge {
        pub(crate) fn new(response: serde_json::Value) -> Self {
            Self {
                response,
                log: Mutex::new(Vec::new()),
            }
        }

        pub(crate) fn calls(&self) -> Vec<(String, serde_json::Value)> {
            self.log.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl DeviceBridge for MockDeviceBridge {
        async fn call(
            &self,
            command: &str,
            payload: serde_json::Value,
        ) -> syscity_computer::Result<serde_json::Value> {
            self.log
                .lock()
                .unwrap()
                .push((command.to_string(), payload));
            Ok(self.response.clone())
        }
    }
}
