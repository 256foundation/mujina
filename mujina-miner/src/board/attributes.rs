//! Common systree attributes for hashboards.
//!
//! Each board driver attaches these attributes at startup so the API
//! can identify the board and report its presence regardless of model.

use crate::systree::{Claim, Cursor, MemberStatus, Report, Setting, WriteGuard, in_range};
use crate::tracing::prelude::*;
use crate::transport::UsbDeviceInfo;
use crate::types::Temperature;

/// Display name and systree key prefix for a board model.
///
/// A board's systree key begins with its model prefix because
/// configuration selectors match paths, not attribute values. Including
/// the model in the path allows wildcard rules for an entire model,
/// such as `/boards/emberone-00-*`. The prefix also prevents key
/// collisions when two different models share a serial number.
#[derive(Clone, Copy, Debug)]
pub struct BoardModel {
    /// Human-readable model name reported to clients, such as
    /// `Bitaxe Gamma`.
    pub name: &'static str,

    /// Systree key prefix for this model, such as `bitaxe-gamma`.
    pub key: &'static str,
}

/// Common systree attributes shared by all board models.
///
/// Board drivers embed this struct so each board in the systree
/// reports its model and presence status. Cloning produces another set
/// of handles to the same attributes for sharing between a board and
/// its monitor task.
#[derive(Clone)]
pub struct BoardAttributes {
    sys: Cursor,

    /// Board systree key, such as `bitaxe-gamma-e2f5`.
    key: String,

    /// Sanitized identity suffix after the model prefix, such as
    /// `e2f5` or `usb-1-2.3`.
    id: String,

    /// Board presence and health status.
    pub status: Report<MemberStatus>,
}

impl BoardAttributes {
    /// Registers a board in the boards collection and attaches its
    /// common attributes.
    ///
    /// The board key joins the model prefix and sanitized serial into
    /// a single path segment, keeping the collection flat. Sanitization
    /// prevents empty strings, `/`, `*`, `~`, control characters, and
    /// whitespace from corrupting systree paths or selectors.
    ///
    /// The board remains in the systree until the returned [`Claim`]
    /// drops. Marking the model report kept on the claim leaves the
    /// model visible if the board stays in the tree after
    /// disconnecting.
    pub fn attach(sys_boards: &Cursor, model: BoardModel, serial: &str) -> (Self, Claim) {
        let id = sanitize_key_component(serial);
        if id != serial {
            warn!(
                model = model.key,
                raw = %serial,
                sanitized = %id,
                "Sanitized board identity for systree key"
            );
        }
        let key = format!("{}-{id}", model.key);
        let (sys, mut claim) = sys_boards.member(&key);
        let model = sys.report("model", model.name.to_string());
        claim.keep(&model);

        let attrs = Self {
            status: claim.status().clone(),
            sys,
            key,
            id,
        };
        (attrs, claim)
    }

    /// Registers a USB board and attaches its common attributes.
    ///
    /// The USB serial number distinguishes boards of the same model.
    /// When the serial number is missing or empty, the USB port path
    /// is used instead (`usb-<port>`) to avoid key collisions between
    /// boards. A port-based key changes if the board moves to another
    /// USB port, which also invalidates settings saved under that key.
    pub fn attach_usb(
        sys_boards: &Cursor,
        model: BoardModel,
        device: &UsbDeviceInfo,
    ) -> (Self, Claim) {
        let missing_serial = device
            .serial_number
            .as_deref()
            .is_none_or(|s| s.trim().is_empty());
        let raw_id = if missing_serial {
            let path = device.device_path.as_str();
            let place = path.rsplit('/').next().unwrap_or(path);
            format!("usb-{place}")
        } else {
            device.identity()
        };

        let (attrs, claim) = Self::attach(sys_boards, model, &raw_id);
        if missing_serial {
            warn!(
                board = %attrs.key(),
                "Board has no serial number. Its key comes from its USB port \
                 and changes if the board moves to another."
            );
        }
        (attrs, claim)
    }

    /// Returns the board's systree key, such as
    /// `bitaxe-gamma-e2f56f9b`.
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Returns a short, UTF-8-safe identifier derived from the
    /// board's serial or port identity.
    ///
    /// Takes at most 8 characters of a serial number. For a USB
    /// port-based fallback (`usb-<port>`), preserves the `usb-`
    /// prefix and takes at most 8 characters of the port suffix so
    /// sibling ports such as `usb-1-2.3` and `usb-1-2.4` stay
    /// distinct.
    pub fn short_id(&self) -> String {
        const MAX_CHARS: usize = 8;
        if let Some(port) = self.id.strip_prefix("usb-") {
            let short_port: String = port.chars().take(MAX_CHARS).collect();
            format!("usb-{short_port}")
        } else {
            self.id.chars().take(MAX_CHARS).collect()
        }
    }

    /// Returns a UTF-8-safe thread name built from `prefix` and
    /// [`short_id`](Self::short_id).
    pub fn thread_name(&self, prefix: &str) -> String {
        format!("{prefix}-{}", self.short_id())
    }

    /// Returns a cursor pointing to this board in the systree.
    ///
    /// Board drivers attach regulators, fans, sensors, and threads
    /// under this cursor.
    pub fn cursor(&self) -> &Cursor {
        &self.sys
    }

    /// Acquires a write guard on the systree.
    ///
    /// The guard covers the whole tree, not only this board. All
    /// updates written through the guard become visible atomically
    /// when it drops.
    pub fn write(&self) -> WriteGuard<'_> {
        self.sys.write()
    }
}

/// Sanitizes a raw board identity component for safe use in a
/// systree path segment and selector.
///
/// Replaces `/`, `*`, `~`, control characters, and whitespace with
/// `_`, and falls back to `"unknown"` when empty.
fn sanitize_key_component(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    trimmed
        .chars()
        .map(|c| match c {
            '/' | '*' | '~' => '_',
            c if c.is_control() || c.is_whitespace() => '_',
            c => c,
        })
        .collect()
}

/// Attaches a fault temperature setting under `sys`.
///
/// `built_in` is both the default and the upper bound. Clients may
/// lower the threshold down to 0 C, but cannot raise it above
/// `built_in`, so a misconfigured file cannot disable thermal
/// protection.
pub(super) fn fault_temperature(
    sys: &Cursor,
    name: &str,
    built_in: Temperature,
) -> Setting<Temperature> {
    let range = Temperature::from_celsius(0.0)..=built_in;
    sys.setting_checked(name, built_in, in_range(range))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;

    use crate::board::testing::{self, BoardInTree};
    use crate::systree::{Tree, Unconfigured};
    use crate::transport::usb::DevicePath;

    use super::*;

    /// Board model used by unit tests.
    const MODEL: BoardModel = BoardModel {
        name: "Test Board",
        key: "test-board",
    };

    /// Attaches a test board and returns it with the systree root
    /// cursor.
    fn board() -> (Cursor, BoardAttributes, Claim) {
        let root = Tree::new(Arc::new(Unconfigured)).root();
        let (attrs, claim) = BoardAttributes::attach(&root.collection("boards"), MODEL, "e2f5");
        (root, attrs, claim)
    }

    #[test]
    fn a_board_reports_its_model_and_its_presence() {
        let (root, _board, _claim) = board();

        assert_eq!(
            root.render_json(),
            Some(json!({
                "boards": {
                    "test-board-e2f5": {"model": "Test Board", "status": "present"}
                }
            }))
        );
    }

    #[test]
    fn a_board_that_goes_away_says_so() {
        let (root, board, _claim) = board();

        board.write().set(&board.status, MemberStatus::Absent);

        assert_eq!(
            root.child("boards")
                .child("test-board-e2f5")
                .child("status")
                .render_json(),
            Some(json!("absent"))
        );
    }

    #[test]
    fn two_boards_with_no_serial_number_take_two_keys() {
        let boards = Tree::new(Arc::new(Unconfigured))
            .root()
            .collection("boards");
        let on_port = |port: &str| UsbDeviceInfo {
            device_path: DevicePath::new(format!("/sys/devices/usb1/1-2/{port}")),
            ..Default::default()
        };

        let _first = BoardAttributes::attach_usb(&boards, MODEL, &on_port("1-2.3"));
        let _second = BoardAttributes::attach_usb(&boards, MODEL, &on_port("1-2.4"));

        let keys: Vec<_> = boards
            .render_json()
            .expect("two boards")
            .as_object()
            .expect("a collection")
            .keys()
            .cloned()
            .collect();
        assert_eq!(keys, ["test-board-usb-1-2.3", "test-board-usb-1-2.4"]);
    }

    /// Attaches a test board with a built-in fault temperature of 70 C.
    fn board_with_fault_temperature() -> (BoardInTree, Setting<Temperature>) {
        let board = BoardInTree::attach(testing::MODEL);
        let built_in = Temperature::from_celsius(70.0);
        let fault = fault_temperature(board.board.cursor(), "temperature_fault", built_in);
        (board, fault)
    }

    fn degrees(fault: &Setting<Temperature>) -> f32 {
        fault.get().as_degrees_c()
    }

    #[test]
    fn a_fault_temperature_is_the_built_in_value_until_a_client_sets_it() {
        let (board, fault) = board_with_fault_temperature();

        assert_eq!(degrees(&fault), 70.0);
        assert_eq!(board.read("temperature_fault_c"), json!(70.0));
    }

    #[test]
    fn a_client_lowers_a_fault_temperature_as_far_as_0_c() {
        let (board, fault) = board_with_fault_temperature();

        board
            .store(&[("temperature_fault_c", json!(65.0))])
            .expect("a lower fault temperature");
        assert_eq!(degrees(&fault), 65.0);

        board
            .store(&[("temperature_fault_c", json!(0.0))])
            .expect("the lowest fault temperature");
        assert_eq!(degrees(&fault), 0.0);
    }

    #[test]
    fn a_fault_temperature_above_the_built_in_value_is_refused() {
        let (board, fault) = board_with_fault_temperature();
        board
            .store(&[("temperature_fault_c", json!(65.0))])
            .expect("a lower fault temperature");

        let refused = board.store(&[("temperature_fault_c", json!(70.5))]);

        assert!(refused.is_err(), "a value above the built-in one");
        assert_eq!(degrees(&fault), 65.0);
        board
            .store(&[("temperature_fault_c", json!(70.0))])
            .expect("the built-in value again");
    }

    #[test]
    fn a_negative_fault_temperature_is_refused() {
        let (board, fault) = board_with_fault_temperature();

        let refused = board.store(&[("temperature_fault_c", json!(-0.5))]);

        assert!(refused.is_err(), "a value under 0 C");
        assert_eq!(degrees(&fault), 70.0);
    }

    #[test]
    fn thread_name_is_utf8_safe_for_multibyte_serials() {
        let boards = Tree::new(Arc::new(Unconfigured))
            .root()
            .collection("boards");
        // Byte offsets: 0 is 'a' (1 byte), then 2-byte characters at
        // 1..3, 3..5, 5..7, and 7..9, so byte index 8 falls inside a
        // character.
        let serial = format!("a{}", "\u{00e9}".repeat(9));
        let (attrs, _claim) = BoardAttributes::attach(&boards, MODEL, &serial);

        let expected_short = format!("a{}", "\u{00e9}".repeat(7));
        assert_eq!(attrs.short_id(), expected_short);
        assert_eq!(attrs.thread_name("Test"), format!("Test-{expected_short}"));
    }

    #[test]
    fn thread_name_distinguishes_serial_less_boards_by_port() {
        let boards = Tree::new(Arc::new(Unconfigured))
            .root()
            .collection("boards");
        let on_port = |port: &str, serial: Option<&str>| UsbDeviceInfo {
            device_path: DevicePath::new(format!("/sys/devices/usb1/1-2/{port}")),
            serial_number: serial.map(String::from),
            ..Default::default()
        };

        let (first, _c1) = BoardAttributes::attach_usb(&boards, MODEL, &on_port("1-2.3", None));
        let (second, _c2) =
            BoardAttributes::attach_usb(&boards, MODEL, &on_port("1-2.4", Some("")));

        assert_eq!(first.thread_name("Test"), "Test-usb-1-2.3");
        assert_eq!(second.thread_name("Test"), "Test-usb-1-2.4");
        assert_ne!(first.thread_name("Test"), second.thread_name("Test"));
    }

    #[test]
    fn attach_sanitizes_empty_and_reserved_key_characters() {
        let boards = Tree::new(Arc::new(Unconfigured))
            .root()
            .collection("boards");

        let (empty, _c1) = BoardAttributes::attach(&boards, MODEL, "");
        assert_eq!(empty.key(), "test-board-unknown");

        let (whitespace, _c2) = BoardAttributes::attach(&boards, MODEL, "   ");
        assert_eq!(whitespace.key(), "test-board-unknown");

        let (slashed, _c3) = BoardAttributes::attach(&boards, MODEL, "a/b*c~d e");
        assert_eq!(slashed.key(), "test-board-a_b_c_d_e");
        assert!(!slashed.key().contains('/'));
        assert!(!slashed.key().contains('*'));
        assert!(!slashed.key().contains('~'));
    }
}
