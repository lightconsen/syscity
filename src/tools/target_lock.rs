pub use syscity_computer::platform_tools::target_lock::*;

#[cfg(test)]
mod tests {
    use super::*;

    /// A call with no serial keeps the old, kind-wide behaviour: it cannot name
    /// the device adb will pick, so it must not pretend to.
    #[tokio::test]
    async fn an_unnamed_device_takes_the_kind_lock() {
        use crate::computer::platform::android::device_lock_key;
        assert_eq!(device_lock_key(&None), ANDROID);
        assert_eq!(
            device_lock_key(&Some("emulator-5554".to_string())),
            android_device("emulator-5554")
        );
    }
}
