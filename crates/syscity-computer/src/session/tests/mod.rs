//! Unit tests for the computer session, split by concern.

use crate::headless::HeadlessComputerAdapter;
use crate::session::*;
use crate::types::{MouseButton, Rect, Tri, WaitCondition};
use crate::ActionEvidence;

mod delivery;
mod fixtures;
mod ladder;
mod linux_preflight;
mod native_preflight;
mod perception;
mod preflight;
mod safety;
mod settling;
mod typed;
mod verify;
