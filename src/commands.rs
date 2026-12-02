//! Application commands: what a menu item (and, progressively, a keyboard shortcut)
//! asks the shell to do. The menu emits [`Command`] values; the shell executes them in
//! one place, so a menu entry and its shortcut cannot drift apart.

use crate::format::{Block, Inline};
use crate::table_edit::TableOp;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    New,
    Open,
    /// Open entry `i` of File → Open Recent.
    OpenRecent(usize),
    ClearRecent,
    Save,
    SaveAs,
    /// Re-read the active document from disk (asks first if it has unsaved changes).
    Reload,
    ExportPdf,
    CloseTab,
    Quit,
    Undo,
    Redo,
    Cut,
    Copy,
    /// Copy the selection rendered as HTML (with the Markdown as plain text).
    CopyAsHtml,
    /// Paste, converting rich (HTML) clipboard content to Markdown.
    Paste,
    /// Paste the clipboard's plain text as is.
    PasteWithoutStyle,
    SelectAll,
    /// Toggle an inline style on the selection (or the word at the caret).
    Inline(Inline),
    /// Set a paragraph style on the selected lines.
    Block(Block),
    InsertLink,
    InsertImage,
    InsertCodeBlock,
    /// An empty two-by-two table, as a block of its own.
    InsertTable,
    /// A footnote: its reference at the caret, its definition at the document's end.
    InsertFootnote,
    /// Replace the misspelled word of the context menu with its suggestion `i`.
    SpellReplace(usize),
    /// Add the misspelled word of the context menu to the personal dictionary.
    SpellAddWord,
    /// A structural edit of the table at the caret (context menu → Table).
    Table(TableOp),
    Preferences,
    /// Help → About: the program's name, version, license and components.
    About,
    /// Help → Check for Updates…: ask GitHub for a newer release now.
    CheckForUpdates,
    Find,
    Replace,
    /// The next / previous match of the find bar (opening it when closed).
    FindNext,
    FindPrev,
    ToggleOutline,
    ToggleLineNumbers,
    ToggleGitDiff,
    /// Switch between the light and the dark theme (and stop following the system).
    ToggleDarkMode,
    /// Jump to heading `i` of the active document (table of contents).
    GoToHeading(usize),
    ZoomIn,
    ZoomOut,
    ResetZoom,
    /// Back to where the caret was before the last jump (across documents).
    PrevLocation,
    /// Forward again, undoing a Previous Location.
    NextLocation,
    /// The caret to the next / previous Git difference (with View → Git Differences on).
    NextChange,
    PrevChange,
    NextTab,
    PrevTab,
    /// Tab-strip actions, by tab index.
    SwitchTab(usize),
    CloseTabAt(usize),
    CloseOtherTabs(usize),
    CloseAllTabs,
    CopyPath(usize),
    RevealInFileManager(usize),
    MoveTab {
        from: usize,
        to: usize,
    },
}

impl Command {
    /// Shortcut label shown next to the menu entry.
    pub fn shortcut(self) -> &'static str {
        match self {
            Command::New => "Ctrl+N",
            Command::Open => "Ctrl+O",
            Command::Save => "Ctrl+S",
            Command::SaveAs => "Ctrl+Shift+S",
            Command::ExportPdf => "Ctrl+E",
            Command::Reload => "F5",
            Command::CloseTab => "Ctrl+W",
            Command::Quit => "Ctrl+Q",
            Command::Undo => "Ctrl+Z",
            Command::Redo => "Ctrl+Shift+Z",
            Command::Cut => "Ctrl+X",
            Command::Copy => "Ctrl+C",
            Command::Paste => "Ctrl+V",
            Command::CopyAsHtml => "Ctrl+Shift+C",
            Command::PasteWithoutStyle => "Ctrl+Shift+V",
            Command::Inline(Inline::Bold) => "Ctrl+B",
            Command::Inline(Inline::Italic) => "Ctrl+I",
            Command::Inline(Inline::Strikethrough) => "Ctrl+Shift+X",
            Command::Inline(Inline::Highlight) => "Ctrl+Shift+H",
            Command::Inline(Inline::Code) => "Ctrl+`",
            Command::Block(Block::Normal) => "Ctrl+Alt+0",
            Command::Block(Block::Heading(1)) => "Ctrl+Alt+1",
            Command::Block(Block::Heading(2)) => "Ctrl+Alt+2",
            Command::Block(Block::Heading(3)) => "Ctrl+Alt+3",
            Command::Block(Block::Heading(4)) => "Ctrl+Alt+4",
            Command::Block(Block::Heading(5)) => "Ctrl+Alt+5",
            Command::Block(Block::Numbered) => "Ctrl+Shift+7",
            Command::Block(Block::Bulleted) => "Ctrl+Shift+8",
            Command::Block(Block::Quote) => "Ctrl+Shift+9",
            Command::InsertLink => "Ctrl+K",
            Command::InsertImage => "Ctrl+Shift+I",
            Command::InsertCodeBlock => "Ctrl+Shift+K",
            Command::SelectAll => "Ctrl+A",
            Command::Preferences => "Ctrl+,",
            Command::ZoomIn => "Ctrl++",
            Command::ZoomOut => "Ctrl+-",
            Command::ResetZoom => "Ctrl+0",
            Command::Find => "Ctrl+F",
            Command::Replace => "Ctrl+H",
            Command::FindNext => "F3",
            Command::FindPrev => "Shift+F3",
            Command::ToggleOutline => "Ctrl+Shift+O",
            Command::PrevLocation => "Alt+Left",
            Command::NextLocation => "Alt+Right",
            Command::NextChange => "Ctrl+Down",
            Command::PrevChange => "Ctrl+Up",
            Command::NextTab => "Ctrl+Tab",
            Command::PrevTab => "Ctrl+Shift+Tab",
            _ => "",
        }
    }
}

impl Command {
    /// The shortcut as shown on this platform: macOS menus name Cmd (which the shell
    /// accepts wherever Ctrl is) and Option instead of Ctrl and Alt. Tab switching keeps
    /// Ctrl, the key it uses on every platform (as browsers do).
    pub fn shortcut_label(self) -> std::borrow::Cow<'static, str> {
        let label = self.shortcut();
        // On macOS Option+←/→ moves by word, Cmd+←/→ to the line boundary and Ctrl+←/→
        // switches Spaces: locations use Ctrl+Cmd+←/→ there (as Xcode's Go Back /
        // Forward). Ctrl+↑/↓ is Mission Control's, so Git differences use Cmd+↑/↓.
        if cfg!(target_os = "macos") {
            match self {
                Command::PrevLocation => return "Ctrl+Cmd+Left".into(),
                Command::NextLocation => return "Ctrl+Cmd+Right".into(),
                Command::FindNext => return "F3 / Cmd+G".into(),
                Command::FindPrev => return "Shift+F3 / Cmd+Shift+G".into(),
                Command::NextChange => return "Cmd+Down".into(),
                Command::PrevChange => return "Cmd+Up".into(),
                _ => {}
            }
        }
        if cfg!(target_os = "macos") && !matches!(self, Command::NextTab | Command::PrevTab) {
            label
                .replace("Ctrl+", "Cmd+")
                .replace("Alt+", "Option+")
                .into()
        } else {
            label.into()
        }
    }
}

/// Previous / Next Location for a key press: Alt+← / Alt+→ (alone) on Windows and
/// Linux; Ctrl+Cmd+← / Ctrl+Cmd+→ on macOS, where Option+←/→ moves by word, Cmd+←/→ to
/// the line boundary and Ctrl+←/→ switches Spaces. `cmd` is Cmd (Super) on macOS; `ctrl`
/// is Ctrl.
pub fn location_shortcut(
    key: &winit::keyboard::Key,
    ctrl: bool,
    shift: bool,
    alt: bool,
    cmd: bool,
) -> Option<Command> {
    use winit::keyboard::{Key, NamedKey};
    let ours = if cfg!(target_os = "macos") {
        ctrl && cmd && !alt && !shift
    } else {
        alt && !ctrl && !shift && !cmd
    };
    if !ours {
        return None;
    }
    match key {
        Key::Named(NamedKey::ArrowLeft) => Some(Command::PrevLocation),
        Key::Named(NamedKey::ArrowRight) => Some(Command::NextLocation),
        _ => None,
    }
}

/// Next / Previous Git Difference for a key press: Ctrl+↓ / Ctrl+↑ (alone) on Windows
/// and Linux; Cmd+↓ / Cmd+↑ (alone) on macOS, where Ctrl+↑/↓ belongs to Mission Control.
/// `cmd` is Cmd (Super) on macOS; `ctrl` is Ctrl.
pub fn change_shortcut(
    key: &winit::keyboard::Key,
    ctrl: bool,
    shift: bool,
    alt: bool,
    cmd: bool,
) -> Option<Command> {
    use winit::keyboard::{Key, NamedKey};
    let ours = if cfg!(target_os = "macos") {
        cmd && !alt && !ctrl && !shift
    } else {
        ctrl && !alt && !shift && !cmd
    };
    if !ours {
        return None;
    }
    match key {
        Key::Named(NamedKey::ArrowUp) => Some(Command::PrevChange),
        Key::Named(NamedKey::ArrowDown) => Some(Command::NextChange),
        _ => None,
    }
}

/// Find Next / Find Previous for a key press: F3 / Shift+F3, and on macOS also Cmd+G /
/// Cmd+Shift+G (its usual keys: F3 is a media key there). `cmd` is Cmd (Super) on macOS.
pub fn find_step_shortcut(
    key: &winit::keyboard::Key,
    ctrl: bool,
    shift: bool,
    alt: bool,
    cmd: bool,
) -> Option<Command> {
    use winit::keyboard::{Key, NamedKey};
    let step = |shift| {
        Some(if shift {
            Command::FindPrev
        } else {
            Command::FindNext
        })
    };
    if alt || ctrl {
        return None;
    }
    match key {
        Key::Named(NamedKey::F3) if !cmd => step(shift),
        Key::Character(c) if cfg!(target_os = "macos") && cmd && c.eq_ignore_ascii_case("g") => {
            step(shift)
        }
        _ => None,
    }
}

/// Cut / Copy / Paste for a key press: Ctrl+X / C / V, and the older Shift+Delete,
/// Ctrl+Insert and Shift+Insert (as most Windows and Linux programs accept). `ctrl` is
/// Ctrl or Cmd. Ctrl+Shift+C / V (Copy as HTML, Paste without style) are not these.
pub fn clipboard_shortcut(
    key: &winit::keyboard::Key,
    ctrl: bool,
    shift: bool,
    alt: bool,
) -> Option<Command> {
    use winit::keyboard::{Key, NamedKey};
    if alt {
        return None;
    }
    match key {
        Key::Named(NamedKey::Insert) if ctrl && !shift => Some(Command::Copy),
        Key::Named(NamedKey::Insert) if shift && !ctrl => Some(Command::Paste),
        Key::Named(NamedKey::Delete) if shift && !ctrl => Some(Command::Cut),
        Key::Character(c) if ctrl && !shift => match c.to_ascii_lowercase().as_str() {
            "x" => Some(Command::Cut),
            "c" => Some(Command::Copy),
            "v" => Some(Command::Paste),
            _ => None,
        },
        _ => None,
    }
}

/// The formatting / clipboard command for a key press in the document, if any.
/// `key` is the logical key, `code` the physical one (digits and the backquote are read
/// physically: with Shift or AltGr layouts turn them into other characters).
pub fn format_shortcut(
    key: &winit::keyboard::Key,
    code: winit::keyboard::PhysicalKey,
    ctrl: bool,
    shift: bool,
    alt: bool,
) -> Option<Command> {
    use winit::keyboard::{Key, KeyCode, PhysicalKey};
    if !ctrl {
        return None;
    }
    if let PhysicalKey::Code(code) = code {
        let digit = match code {
            KeyCode::Digit0 => Some(0),
            KeyCode::Digit1 => Some(1),
            KeyCode::Digit2 => Some(2),
            KeyCode::Digit3 => Some(3),
            KeyCode::Digit4 => Some(4),
            KeyCode::Digit5 => Some(5),
            KeyCode::Digit7 => Some(7),
            KeyCode::Digit8 => Some(8),
            KeyCode::Digit9 => Some(9),
            _ => None,
        };
        match (digit, shift, alt) {
            (Some(0), false, true) => return Some(Command::Block(Block::Normal)),
            (Some(n @ 1..=5), false, true) => return Some(Command::Block(Block::Heading(n))),
            (Some(7), true, false) => return Some(Command::Block(Block::Numbered)),
            (Some(8), true, false) => return Some(Command::Block(Block::Bulleted)),
            (Some(9), true, false) => return Some(Command::Block(Block::Quote)),
            _ => {}
        }
        if code == KeyCode::Backquote && !alt {
            return Some(Command::Inline(Inline::Code));
        }
    }
    if alt {
        return None;
    }
    let Key::Character(c) = key else {
        return None;
    };
    Some(match (c.to_ascii_lowercase().as_str(), shift) {
        ("b", false) => Command::Inline(Inline::Bold),
        ("i", false) => Command::Inline(Inline::Italic),
        ("x", true) => Command::Inline(Inline::Strikethrough),
        ("h", true) => Command::Inline(Inline::Highlight),
        ("k", false) => Command::InsertLink,
        ("k", true) => Command::InsertCodeBlock,
        ("i", true) => Command::InsertImage,
        ("c", true) => Command::CopyAsHtml,
        ("v", true) => Command::PasteWithoutStyle,
        ("v", false) => Command::Paste,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::keyboard::{Key, KeyCode, PhysicalKey, SmolStr};

    fn ch(c: &str) -> Key {
        Key::Character(SmolStr::new(c))
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn location_shortcuts_are_bare_alt_arrows() {
        use winit::keyboard::NamedKey;
        let left = Key::Named(NamedKey::ArrowLeft);
        let right = Key::Named(NamedKey::ArrowRight);
        let f = location_shortcut;
        assert_eq!(
            f(&left, false, false, true, false),
            Some(Command::PrevLocation)
        );
        assert_eq!(
            f(&right, false, false, true, false),
            Some(Command::NextLocation)
        );
        assert_eq!(f(&left, false, false, false, false), None);
        assert_eq!(f(&left, true, false, true, false), None);
        assert_eq!(f(&left, false, true, true, false), None);
        assert_eq!(f(&ch("["), false, false, true, false), None);
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn change_shortcuts_are_bare_ctrl_arrows() {
        use winit::keyboard::NamedKey;
        let up = Key::Named(NamedKey::ArrowUp);
        let down = Key::Named(NamedKey::ArrowDown);
        let f = change_shortcut;
        assert_eq!(f(&up, true, false, false, false), Some(Command::PrevChange));
        assert_eq!(
            f(&down, true, false, false, false),
            Some(Command::NextChange)
        );
        // Plain arrows move the caret; Ctrl+Shift+arrows extend the selection.
        assert_eq!(f(&up, false, false, false, false), None);
        assert_eq!(f(&up, true, true, false, false), None);
        assert_eq!(f(&down, true, false, true, false), None);
        assert_eq!(
            f(&Key::Named(NamedKey::ArrowLeft), true, false, false, false),
            None
        );
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn mac_location_shortcuts_are_ctrl_cmd_arrows() {
        use winit::keyboard::NamedKey;
        let left = Key::Named(NamedKey::ArrowLeft);
        let right = Key::Named(NamedKey::ArrowRight);
        let f = location_shortcut;
        assert_eq!(
            f(&left, true, false, false, true),
            Some(Command::PrevLocation)
        );
        assert_eq!(
            f(&right, true, false, false, true),
            Some(Command::NextLocation)
        );
        // Option+arrows move by word, Cmd+arrows to the line boundary, Ctrl+arrows
        // switch Spaces; Shift or Option added are not these.
        assert_eq!(f(&left, false, false, true, false), None);
        assert_eq!(f(&left, false, false, false, true), None);
        assert_eq!(f(&left, true, false, false, false), None);
        assert_eq!(f(&left, true, true, false, true), None);
        assert_eq!(f(&left, true, false, true, true), None);
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn mac_change_shortcuts_are_bare_cmd_arrows() {
        use winit::keyboard::NamedKey;
        let up = Key::Named(NamedKey::ArrowUp);
        let down = Key::Named(NamedKey::ArrowDown);
        let f = change_shortcut;
        assert_eq!(f(&up, false, false, false, true), Some(Command::PrevChange));
        assert_eq!(
            f(&down, false, false, false, true),
            Some(Command::NextChange)
        );
        // Cmd+Shift+arrows select to the document boundary; Ctrl+arrows are the system's.
        assert_eq!(f(&up, false, true, false, true), None);
        assert_eq!(f(&up, true, false, false, false), None);
        assert_eq!(f(&down, false, false, true, true), None);
    }

    #[test]
    fn find_step_shortcuts_are_f3() {
        use winit::keyboard::NamedKey;
        let f3 = Key::Named(NamedKey::F3);
        let f = find_step_shortcut;
        assert_eq!(f(&f3, false, false, false, false), Some(Command::FindNext));
        assert_eq!(f(&f3, false, true, false, false), Some(Command::FindPrev));
        assert_eq!(f(&f3, true, false, false, false), None);
        assert_eq!(f(&f3, false, false, true, false), None);
        assert_eq!(
            f(&ch("g"), false, false, false, true),
            cfg!(target_os = "macos").then_some(Command::FindNext)
        );
    }

    #[test]
    fn clipboard_shortcuts_include_the_insert_and_delete_ones() {
        use winit::keyboard::NamedKey;
        let ins = Key::Named(NamedKey::Insert);
        let del = Key::Named(NamedKey::Delete);
        let f = clipboard_shortcut;
        assert_eq!(f(&ins, true, false, false), Some(Command::Copy));
        assert_eq!(f(&ins, false, true, false), Some(Command::Paste));
        assert_eq!(f(&del, false, true, false), Some(Command::Cut));
        assert_eq!(f(&ch("x"), true, false, false), Some(Command::Cut));
        assert_eq!(f(&ch("C"), true, false, false), Some(Command::Copy));
        assert_eq!(f(&ch("v"), true, false, false), Some(Command::Paste));
        // Plain Insert / Delete, Ctrl+Delete (delete word), Ctrl+Shift+V are not these.
        assert_eq!(f(&ins, false, false, false), None);
        assert_eq!(f(&del, false, false, false), None);
        assert_eq!(f(&del, true, false, false), None);
        assert_eq!(f(&ch("v"), true, true, false), None);
        assert_eq!(f(&ch("c"), true, false, true), None);
    }

    #[test]
    fn format_shortcuts_map_and_leave_existing_ones_alone() {
        let code = |c| PhysicalKey::Code(c);
        let none = PhysicalKey::Code(KeyCode::KeyQ);
        let f = |k: &Key, p, shift, alt| format_shortcut(k, p, true, shift, alt);
        assert_eq!(
            f(&ch("b"), code(KeyCode::KeyB), false, false),
            Some(Command::Inline(Inline::Bold))
        );
        assert_eq!(
            f(&ch("X"), code(KeyCode::KeyX), true, false),
            Some(Command::Inline(Inline::Strikethrough))
        );
        assert_eq!(
            f(&ch("V"), code(KeyCode::KeyV), true, false),
            Some(Command::PasteWithoutStyle)
        );
        assert_eq!(
            f(&ch("v"), code(KeyCode::KeyV), false, false),
            Some(Command::Paste)
        );
        // Digits are physical: Ctrl+Shift+8 is "(" on an Italian layout.
        assert_eq!(
            f(&ch("("), code(KeyCode::Digit8), true, false),
            Some(Command::Block(Block::Bulleted))
        );
        assert_eq!(
            f(&ch("3"), code(KeyCode::Digit3), false, true),
            Some(Command::Block(Block::Heading(3)))
        );
        assert_eq!(
            f(&ch("0"), code(KeyCode::Digit0), false, true),
            Some(Command::Block(Block::Normal))
        );
        // Not ours: Ctrl+0 (reset zoom), Ctrl+Shift+1..6 (fold levels), plain Ctrl+X/C.
        assert_eq!(f(&ch("0"), code(KeyCode::Digit0), false, false), None);
        assert_eq!(f(&ch("!"), code(KeyCode::Digit1), true, false), None);
        assert_eq!(f(&ch("x"), code(KeyCode::KeyX), false, false), None);
        assert_eq!(f(&ch("c"), code(KeyCode::KeyC), false, false), None);
        assert_eq!(f(&ch("s"), none, false, false), None);
        // Without Ctrl nothing is a shortcut.
        assert_eq!(
            format_shortcut(&ch("b"), code(KeyCode::KeyB), false, false, false),
            None
        );
    }
}
