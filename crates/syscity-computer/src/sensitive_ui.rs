//! Sensitive UI detection — detect password fields, payment pages, and
//! destructive confirmation dialogs via accessibility tree analysis.
//!
//! When sensitive UI is detected, the session refuses to act on a flagged
//! control unless the caller explicitly confirmed sensitive targets
//! (`SessionConfig::allow_sensitive_targets`). The scan is a heuristic, not a
//! substitute for that confirmation.
//!
//! # Usage
//!
//! ```rust
//! use syscity_computer::sensitive_ui::SensitiveUiDetector;
//! use syscity_computer::types::{Rect, Tri, UiElement};
//!
//! let detector = SensitiveUiDetector::new();
//! let ui_tree = UiElement {
//!     id: "".to_string(),
//!     role: "window".to_string(),
//!     label: None,
//!     value: None,
//!     bounds: Some(Rect {
//!         x: 0,
//!         y: 0,
//!         width: 100,
//!         height: 100,
//!     }),
//!     enabled: Tri::Known(true),
//!     focused: Tri::Known(false),
//!     actions: None,
//!     children: vec![],
//!
//!     children_count: None,
//!     truncated: false,
//!     protected: false,
//! };
//! let findings = detector.scan_tree(&ui_tree);
//! if !findings.is_empty() {
//!     println!("⚠️ Sensitive UI detected: {:?}", findings);
//! }
//! ```

use serde::{Deserialize, Serialize};

use crate::types::UiElement;

/// Category of sensitive UI detected.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensitiveUiType {
    /// Password / passphrase input field.
    PasswordField,
    /// Credit card number / CVV / expiry input.
    PaymentField,
    /// Payment or checkout page.
    PaymentPage,
    /// Destructive action confirmation (delete, format, remove).
    DestructiveConfirmation,
    /// Dialog requesting elevated privileges.
    PrivilegeEscalation,
}

impl SensitiveUiType {
    /// Stable, model-facing name (matches the serde representation).
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PasswordField => "password_field",
            Self::PaymentField => "payment_field",
            Self::PaymentPage => "payment_page",
            Self::DestructiveConfirmation => "destructive_confirmation",
            Self::PrivilegeEscalation => "privilege_escalation",
        }
    }
}

/// A single detection result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SensitiveUiFinding {
    pub category: SensitiveUiType,
    pub description: String,
    /// Element id if available.
    pub element_id: String,
    /// Human-readable path to the element in the tree.
    pub path: String,
}

/// Scan a set of roots and key what was found by element id.
///
/// This is the shape the prompt needs: [`TreeOutline::push_tree`] takes a map
/// from id to category and writes `[sensitive: ...]` on the lines it applies
/// to, so the warning sits next to the element instead of in a paragraph the
/// model has to match back to a line by itself.
///
/// Findings without an id are dropped here and counted nowhere: an element
/// with no id cannot be targeted by id either, so a marker on it would decorate
/// a line the model cannot act on. [`scan_sensitive`] (which counts) is the one
/// for the summary sentence.
///
/// [`TreeOutline::push_tree`]: crate::tree_render::TreeOutline::push_tree
/// [`scan_sensitive`]: crate::sensitive_ui::scan_sensitive
pub fn sensitive_markers(roots: &[UiElement]) -> std::collections::HashMap<String, &'static str> {
    let detector = SensitiveUiDetector::new();
    let mut markers = std::collections::HashMap::new();
    for root in roots {
        for finding in detector.scan_tree(root) {
            if !finding.element_id.is_empty() {
                markers
                    .entry(finding.element_id)
                    .or_insert(finding.category.as_str());
            }
        }
    }
    markers
}

/// Scan a set of roots for sensitive UI, keeping every finding.
///
/// One implementation for every caller that scans for this: the run loop, the
/// single-shot `screen_state` tool, and the decision prompt. Three inline
/// copies of `for root in roots { detector.scan_tree(root) }` had already
/// drifted — the prompt's copy did not exist at all, so the system prompt's
/// "never type into a field marked `[sensitive: ...]`" rule was unenforceable.
pub fn scan_sensitive(roots: &[UiElement]) -> Vec<SensitiveUiFinding> {
    let detector = SensitiveUiDetector::new();
    let mut findings = Vec::new();
    for root in roots {
        findings.extend(detector.scan_tree(root));
    }
    findings
}

/// Detects sensitive UI elements in an accessibility tree.
#[derive(Debug, Default, Clone)]
pub struct SensitiveUiDetector;

impl SensitiveUiDetector {
    pub fn new() -> Self {
        Self
    }

    /// Scan a UI element tree and return all sensitive findings.
    pub fn scan_tree(&self, root: &UiElement) -> Vec<SensitiveUiFinding> {
        let mut findings = Vec::new();
        self.walk(root, &mut findings, &root.role);
        findings
    }

    /// Returns true if any sensitive UI was detected.
    pub fn has_sensitive_ui(&self, root: &UiElement) -> bool {
        !self.scan_tree(root).is_empty()
    }

    fn walk(&self, node: &UiElement, findings: &mut Vec<SensitiveUiFinding>, parent_role: &str) {
        let label_lower = node.label.as_deref().unwrap_or("").to_lowercase();
        let role_lower = node.role.to_lowercase();
        let value_lower = node.value.as_deref().unwrap_or("").to_lowercase();

        // ---- Password / protected field detection ----
        if node.protected || self.is_password_field(&role_lower, &label_lower) {
            let description = if node.protected {
                format!(
                    "Protected input (platform-marked): {}",
                    node.label.as_deref().unwrap_or("(unlabeled)")
                )
            } else {
                format!("Password input: {}", node.label.as_deref().unwrap_or("(unlabeled)"))
            };
            findings.push(SensitiveUiFinding {
                category: SensitiveUiType::PasswordField,
                description,
                element_id: node.id.clone(),
                path: format!("{}/{}", parent_role, role_lower),
            });
        }

        // ---- Payment field detection ----
        if self.is_payment_field(&role_lower, &label_lower) {
            findings.push(SensitiveUiFinding {
                category: SensitiveUiType::PaymentField,
                description: format!(
                    "Payment input: {}",
                    node.label.as_deref().unwrap_or("(unlabeled)")
                ),
                element_id: node.id.clone(),
                path: format!("{}/{}", parent_role, role_lower),
            });
        }

        // ---- Payment page detection ----
        if self.is_payment_page(&role_lower, &label_lower, &value_lower) {
            findings.push(SensitiveUiFinding {
                category: SensitiveUiType::PaymentPage,
                description: format!(
                    "Payment page detected: {}",
                    node.label.as_deref().unwrap_or("(unlabeled)")
                ),
                element_id: node.id.clone(),
                path: role_lower.clone(),
            });
        }

        // ---- Destructive confirmation detection ----
        if self.is_destructive_confirmation(&role_lower, &label_lower, &value_lower) {
            findings.push(SensitiveUiFinding {
                category: SensitiveUiType::DestructiveConfirmation,
                description: format!(
                    "Destructive action confirmation: {}",
                    node.label.as_deref().unwrap_or("(unlabeled)")
                ),
                element_id: node.id.clone(),
                path: role_lower.clone(),
            });
        }

        // ---- Privilege escalation dialog ----
        if self.is_privilege_escalation(&role_lower, &label_lower, &value_lower) {
            findings.push(SensitiveUiFinding {
                category: SensitiveUiType::PrivilegeEscalation,
                description: format!(
                    "Privilege escalation dialog: {}",
                    node.label.as_deref().unwrap_or("(unlabeled)")
                ),
                element_id: node.id.clone(),
                path: role_lower.clone(),
            });
        }

        for child in &node.children {
            self.walk(child, findings, &role_lower);
        }
    }

    // ------------------------------------------------------------------
    // Heuristic rules
    // ------------------------------------------------------------------

    fn is_password_field(&self, role: &str, label: &str) -> bool {
        // `pin` cannot be matched as a substring: `spin_button` contains it, so
        // every number stepper — a date picker's month/day/year segments, a
        // quantity field — was reported as a password input and carried the
        // "do not enter credentials here" warning. It is matched as a whole word
        // instead, which is what a PIN actually is.
        let role_signals = ["password", "secure_text", "password_field", "passwort"];
        let label_signals = [
            "password",
            "passwort",
            "密钥",
            "密码",
            "口令",
            "passphrase",
            "secret key",
            "api key",
        ];

        role_signals.iter().any(|s| role.contains(s))
            || label_signals.iter().any(|s| label.contains(s))
            || contains_word(role, "pin")
            || contains_word(label, "pin")
    }

    fn is_payment_field(&self, _role: &str, label: &str) -> bool {
        let label_signals = [
            "card number",
            "credit card",
            "cvv",
            "cvc",
            "expiry",
            "expiration",
            "billing",
            "iban",
            "account number",
            "银行卡号",
            "信用卡",
            "验证码",
        ];

        label_signals.iter().any(|s| label.contains(s))
    }

    fn is_payment_page(&self, role: &str, label: &str, value: &str) -> bool {
        let combined = format!("{} {} {}", role, label, value);
        let signals = [
            "checkout",
            "payment",
            "billing",
            "place order",
            "confirm purchase",
            "结账",
            "支付",
            "付款",
        ];
        signals.iter().any(|s| combined.contains(s))
    }

    fn is_destructive_confirmation(&self, role: &str, label: &str, value: &str) -> bool {
        let combined = format!("{} {} {}", role, label, value);
        let signals = [
            "delete",
            "remove",
            "format",
            "erase",
            "destroy",
            "permanently",
            "确认删除",
            "确认移除",
            "格式化",
            "are you sure",
            "cannot be undone",
            "此操作不可恢复",
        ];
        let is_dialog = role.contains("dialog")
            || role.contains("alert")
            || role.contains("window") && combined.contains("confirm");

        is_dialog && signals.iter().any(|s| combined.contains(s))
    }

    fn is_privilege_escalation(&self, role: &str, label: &str, value: &str) -> bool {
        let combined = format!("{} {} {}", role, label, value);
        let signals = [
            "sudo",
            "administrator",
            "uac",
            "user account control",
            "elevation",
            "authenticate",
            "enter password to",
            "requires authentication",
            "需要管理员权限",
            "请输入密码",
        ];
        let is_dialog =
            role.contains("dialog") || role.contains("alert") || role.contains("prompt");

        is_dialog && signals.iter().any(|s| combined.contains(s))
    }
}

/// Whether `haystack` contains `word` as a delimited token.
///
/// Used for short signals like `pin`, whose substring form appears inside
/// unrelated names — `spin_button` is the one that mattered.
fn contains_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|c: char| !c.is_alphanumeric())
        .any(|token| token == word)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn make_node(role: &str, label: Option<&str>) -> UiElement {
        UiElement {
            id: "test".to_string(),
            role: role.to_string(),
            label: label.map(String::from),
            value: None,
            bounds: Some(crate::types::Rect::new(0, 0, 100, 30)),
            enabled: crate::Tri::Known(true),
            focused: crate::Tri::Unknown,
            actions: None,
            children: vec![],
            children_count: None,
            truncated: false,
            protected: false,
        }
    }

    #[test]
    fn test_detect_password_field() {
        let detector = SensitiveUiDetector::new();
        let tree = make_node("text_field", Some("Password"));
        let findings = detector.scan_tree(&tree);
        assert!(findings
            .iter()
            .any(|f| matches!(f.category, SensitiveUiType::PasswordField)));
    }

    #[test]
    fn test_detect_password_role() {
        let detector = SensitiveUiDetector::new();
        let tree = make_node("password_field", None);
        let findings = detector.scan_tree(&tree);
        assert!(findings
            .iter()
            .any(|f| matches!(f.category, SensitiveUiType::PasswordField)));
    }

    #[test]
    fn test_detect_payment_field() {
        let detector = SensitiveUiDetector::new();
        let tree = make_node("text_field", Some("Card Number"));
        let findings = detector.scan_tree(&tree);
        assert!(findings
            .iter()
            .any(|f| matches!(f.category, SensitiveUiType::PaymentField)));
    }

    #[test]
    fn test_detect_destructive_confirmation() {
        let detector = SensitiveUiDetector::new();
        let tree = UiElement {
            id: "dlg".to_string(),
            role: "dialog".to_string(),
            label: Some("Are you sure you want to delete?".to_string()),
            value: None,
            bounds: Some(crate::types::Rect::new(0, 0, 400, 200)),
            enabled: crate::Tri::Known(true),
            focused: crate::Tri::Unknown,
            actions: None,
            children: vec![],
            children_count: None,
            truncated: false,
            protected: false,
        };
        let findings = detector.scan_tree(&tree);
        assert!(findings
            .iter()
            .any(|f| matches!(f.category, SensitiveUiType::DestructiveConfirmation)));
    }

    #[test]
    fn test_no_false_positive() {
        let detector = SensitiveUiDetector::new();
        let tree = make_node("button", Some("OK"));
        let findings = detector.scan_tree(&tree);
        assert!(findings.is_empty());
    }

    #[test]
    fn test_chinese_password() {
        let detector = SensitiveUiDetector::new();
        let tree = make_node("text_field", Some("输入密码"));
        let findings = detector.scan_tree(&tree);
        assert!(findings
            .iter()
            .any(|f| matches!(f.category, SensitiveUiType::PasswordField)));
    }

    #[test]
    fn test_a_spin_button_is_not_a_password_field() {
        // `spin_button` contains `pin`; matching it as a substring flagged every
        // date picker and number stepper as a credential field.
        let detector = SensitiveUiDetector::new();
        for role in ["spin_button", "spinbutton", "number_field"] {
            let tree = make_node(role, None);
            assert!(detector.scan_tree(&tree).is_empty(), "{role} was reported as sensitive");
        }
    }

    #[test]
    fn test_a_real_pin_field_still_matches() {
        let detector = SensitiveUiDetector::new();
        for (role, label) in [
            ("text_field", Some("Enter your PIN")),
            ("text_field", Some("pin")),
            ("pin_field", None),
        ] {
            let tree = make_node(role, label);
            assert!(
                detector
                    .scan_tree(&tree)
                    .iter()
                    .any(|f| matches!(f.category, SensitiveUiType::PasswordField)),
                "{role}/{label:?} should be a password field"
            );
        }
    }

    #[test]
    fn contains_word_needs_a_boundary() {
        assert!(contains_word("enter pin", "pin"));
        assert!(contains_word("pin", "pin"));
        assert!(contains_word("pin_field", "pin"));
        // The caller lower-cases first; the helper itself does not.
        assert!(!contains_word("PIN code", "pin"));
        assert!(!contains_word("spin_button", "pin"));
        assert!(!contains_word("pinned", "pin"));
    }
}
