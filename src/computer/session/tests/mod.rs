//! Unit tests for the computer session, split by concern.

use crate::computer::headless::HeadlessComputerAdapter;
use crate::computer::session::*;
use crate::computer::types::{MouseButton, Rect, Tri, WaitCondition};
use crate::computer::ActionEvidence;

mod delivery;
mod fixtures;
mod ladder;
mod perception;
mod settling;
mod typed;
mod verify;
