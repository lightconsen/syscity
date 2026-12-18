//! Shared adapter wait-loop primitives: wait conditions, process/file checks
//! and block-level ScreenshotStable comparison.

/// Whether a process with that exact name is no longer running.
///
/// Used by the `ProcessExited` wait condition, which no desktop adapter used
/// to handle (it fell through to `false` and timed out every time).
pub async fn process_exited(name: &str) -> bool {
    #[cfg(target_os = "windows")]
    {
        // `tasklist` reports matching image names; an empty match means gone.
        // The filter is passed as an argv element, not through a shell.
        let filter = format!("IMAGENAME eq {name}");
        let output = tokio::process::Command::new("tasklist")
            .args(["/FI", &filter, "/NH"])
            .output()
            .await;
        match output {
            Ok(out) if out.status.success() => {
                let stdout = String::from_utf8_lossy(&out.stdout);
                let exe = format!("{name}.exe");
                let running = stdout.lines().any(|line| {
                    let first = line.split_whitespace().next().unwrap_or("");
                    first.eq_ignore_ascii_case(name) || first.eq_ignore_ascii_case(&exe)
                });
                !running
            }
            // `tasklist` failing is "could not say"; do not claim exited.
            _ => false,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let output = tokio::process::Command::new("pgrep")
            .args(["-x", name])
            .output()
            .await;
        match output {
            Ok(out) => !out.status.success(),
            Err(_) => false,
        }
    }
}

/// Whether two fresh captures agree within `max_pixel_diff` percentage points
/// of changed 32×32 blocks (0–100), using the shared `pixel_diff`.
///
/// Shared by all adapters for `WaitCondition::ScreenshotStable`, which used to
/// be unimplemented and always time out.
pub async fn screenshot_is_stable<A: crate::ComputerAdapter + ?Sized>(
    adapter: &A,
    max_pixel_diff: u32,
) -> bool {
    let Ok(first) = adapter.screenshot_fresh(None).await else {
        return false;
    };
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let Ok(second) = adapter.screenshot_fresh(None).await else {
        return false;
    };
    let diff = crate::screen_state::pixel_diff(&first, &second);
    !diff.decode_failed && diff.change_percentage <= max_pixel_diff as f32
}

/// The two conditions that need platform-specific queries, shared by every
/// desktop adapter's `wait_for`.
///
/// Everything else (tree contains, process exited, file exists, screenshot
/// stable) is answered by the common loop; the tree read and screenshots come
/// from the `ComputerAdapter` supertrait.
#[async_trait::async_trait]
pub trait WaitHost: crate::ComputerAdapter {
    async fn window_title_matches(&self, pattern: &str) -> bool;
    async fn process_running(&self, name: &str) -> bool;
}

/// One `wait_for` loop for every adapter.
pub async fn wait_for_condition<H: WaitHost + ?Sized>(
    host: &H,
    condition: &crate::types::WaitCondition,
    timeout: std::time::Duration,
) -> crate::Result<bool> {
    use crate::types::WaitCondition;
    let deadline = std::time::Instant::now() + timeout;
    let poll_interval = std::time::Duration::from_millis(500);
    loop {
        let matched = match condition {
            WaitCondition::UiTreeContains { role, label } => {
                let tree = host.read_ui_tree(None).await?;
                crate::types::ui_tree_contains(&tree, role, label.as_deref())
            }
            WaitCondition::WindowTitleContains { pattern } => {
                host.window_title_matches(pattern).await
            }
            WaitCondition::ProcessRunning { name } => host.process_running(name).await,
            WaitCondition::ProcessExited { name } => process_exited(name).await,
            WaitCondition::ScreenshotStable { max_pixel_diff, .. } => {
                screenshot_is_stable(host, *max_pixel_diff).await
            }
            WaitCondition::FileExists { path } => {
                tokio::fs::try_exists(path).await.unwrap_or(false)
            }
        };
        if matched {
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(poll_interval).await;
    }
}
