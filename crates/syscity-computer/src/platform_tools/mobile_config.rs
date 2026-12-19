//! Mobile control posture (approval and pacing).

use serde::{Deserialize, Serialize};

/// What an Android tap may do without a human saying yes.
///
/// The rule the phone follows is: a tap that sends something to another
/// person, moves money, places an order or deletes data is classified by its
/// label (see `computer::platform::android::risk`). When a human is reachable
/// it is asked about; when nobody is there it runs and says in its result what
/// it judged the tap to be, so the transcript carries the risk even though no
/// one approved it.
///
/// This is the per-agent knob because it is a judgement about *this* agent's
/// duties — a shopping assistant and a support bot do not need the same
/// answer about a send button.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MobileControlConfig {
    /// Ask a human before an irreversible tap. Default on.
    ///
    /// Turn it off and the taps simply run, with `risk` still reported. It
    /// does not change what happens when no human is reachable: nobody is
    /// asked either way.
    #[serde(default = "default_true")]
    pub ask_before_irreversible: bool,
    /// Which kinds of tap are irreversible enough to ask about when the
    /// switch above is on: `send`, `submit`, `pay`, `delete`, `order`.
    ///
    /// Defaults to all of them except `submit` — a submitted form is undone on
    /// the phone itself, where the others reach another person or an account.
    /// An unknown name is kept in the list and simply never matches.
    #[serde(default = "default_mobile_ask_kinds")]
    pub ask_kinds: Vec<String>,
    /// Pace repeated actions that reach outward, at the speed a person would
    /// make them. Default on; off makes them as fast as the device allows.
    #[serde(default = "default_true")]
    pub pace_outward: bool,
}

fn default_mobile_ask_kinds() -> Vec<String> {
    vec![
        "send".to_string(),
        "pay".to_string(),
        "delete".to_string(),
        "order".to_string(),
    ]
}

impl Default for MobileControlConfig {
    fn default() -> Self {
        Self {
            ask_before_irreversible: true,
            ask_kinds: default_mobile_ask_kinds(),
            pace_outward: true,
        }
    }
}

impl MobileControlConfig {
    /// Whether a tap of this kind should be put to a human.
    pub fn asks(&self, kind: &str) -> bool {
        self.ask_before_irreversible && self.ask_kinds.iter().any(|k| k == kind)
    }
}

fn default_true() -> bool {
    true
}
