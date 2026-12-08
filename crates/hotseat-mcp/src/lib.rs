//! The MCP tools Hotseat serves over the Seat API. Each tool runs one
//! `ControlAction` on a Seat; input tools are refused while a person drives.

/// One MCP tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tool {
    /// The tool's stable name, `seat_` and the action.
    pub name: &'static str,
    /// What the tool does, as MCP clients show it.
    pub description: &'static str,
}

/// Every tool, in the order clients list them.
pub const TOOLS: &[Tool] = &[
    Tool {
        name: "seat_screenshot",
        description: "Capture the Seat's screen, or a part of it, as an image.",
    },
    Tool {
        name: "seat_click",
        description: "Click an accessibility element or a point on the Seat's screen.",
    },
    Tool {
        name: "seat_move",
        description: "Move the pointer to a point on the Seat's screen.",
    },
    Tool {
        name: "seat_drag",
        description: "Press at one point and release at another.",
    },
    Tool {
        name: "seat_scroll",
        description: "Scroll at a point on the Seat's screen.",
    },
    Tool {
        name: "seat_type",
        description: "Type text into the focused window.",
    },
    Tool {
        name: "seat_key",
        description: "Press a key chord, such as Ctrl+C, Alt+Tab or Enter.",
    },
    Tool {
        name: "seat_a11y_tree",
        description: "Read the active window's accessibility tree.",
    },
    Tool {
        name: "seat_windows",
        description: "List the Seat's open windows.",
    },
    Tool {
        name: "seat_focus_window",
        description: "Bring a window to the front and focus it.",
    },
    Tool {
        name: "seat_launch",
        description: "Open a page in the Seat's browser.",
    },
    Tool {
        name: "seat_clipboard_get",
        description: "Read the Seat's clipboard text.",
    },
    Tool {
        name: "seat_clipboard_set",
        description: "Replace the Seat's clipboard text.",
    },
    Tool {
        name: "seat_request_human",
        description: "Hand the Seat to a person, with the reason they should take over.",
    },
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::TOOLS;

    #[test]
    fn tool_names_are_unique_snake_case_and_seat_prefixed() {
        let mut seen = HashSet::new();
        for tool in TOOLS {
            assert!(seen.insert(tool.name), "duplicate {}", tool.name);
            assert!(tool.name.starts_with("seat_"), "{}", tool.name);
            assert!(
                tool.name
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'),
                "{}",
                tool.name
            );
            assert!(tool.description.ends_with('.'), "{}", tool.name);
        }
    }
}
