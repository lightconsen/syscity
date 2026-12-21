//! Browser tool E2E tests
//!
//! Requires:
//! - `browser` feature enabled
//! - LLM provider configured (SYSCITY_TEST_PROVIDER_KEY)
//! - Chrome/Chromium installed on the system

use super::*;

/// Whether a Chrome/Chromium binary is usable on this host.
fn chrome_available() -> bool {
    if std::env::var("CHROME_PATH")
        .ok()
        .is_some_and(|path| !path.trim().is_empty() && std::path::Path::new(&path).exists())
    {
        return true;
    }
    for cmd in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "chrome",
        "chrome.exe",
    ] {
        if std::process::Command::new(cmd)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            return true;
        }
    }
    let candidates = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
    ];
    candidates
        .iter()
        .any(|path| std::path::Path::new(path).exists())
}

fn skip_if_no_chrome() {
    if chrome_available() {
        return;
    }
    if std::env::var("SYSCITY_REQUIRE_CHROME")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
    {
        panic!("Chrome/Chromium is required in CI but was not found");
    }
    eprintln!(
        "Skipping browser E2E test: Chrome/Chromium not found. Install Chrome or set \
         CHROME_PATH env var."
    );
}

#[tokio::test]
#[serial]
#[cfg(feature = "browser")]
async fn tool_browser_navigate_invoked_via_chat() {
    skip_if_no_chrome();
    if !chrome_available() {
        return;
    }
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the browser tool. Navigate to https://example.com and tell me the page title. \
         Do not use any other tool.",
        "browser",
    )
    .await;
}

#[tokio::test]
#[serial]
#[cfg(feature = "browser")]
async fn tool_browser_snapshot_invoked_via_chat() {
    skip_if_no_chrome();
    if !chrome_available() {
        return;
    }
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the browser tool. Navigate to https://example.com, take a snapshot, and list \
         interactive elements. Do not use any other tool.",
        "browser",
    )
    .await;
}

#[tokio::test]
#[serial]
#[cfg(feature = "browser")]
async fn tool_browser_screenshot_invoked_via_chat() {
    skip_if_no_chrome();
    if !chrome_available() {
        return;
    }
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the browser tool. Navigate to https://example.com, take a screenshot, and \
         report the result. Do not use any other tool.",
        "browser",
    )
    .await;
}

#[tokio::test]
#[serial]
#[cfg(feature = "browser")]
async fn tool_browser_pdf_invoked_via_chat() {
    skip_if_no_chrome();
    if !chrome_available() {
        return;
    }
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the browser tool. Navigate to https://example.com and save the page as a PDF. \
         Do not use any other tool.",
        "browser",
    )
    .await;
}

#[tokio::test]
#[serial]
#[cfg(feature = "browser")]
async fn tool_browser_click_and_type_invoked_via_chat() {
    skip_if_no_chrome();
    if !chrome_available() {
        return;
    }
    let _results = run_tool_chat_test(
        free_port(),
        "Use ONLY the browser tool. Navigate to https://example.com, click the 'More \
         information...' link, and tell me what page you land on. Do not use any other tool.",
        "browser",
    )
    .await;
}
