use slint::winit_030::winit::keyboard::{Key, ModifiersState, NamedKey};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction {
    NewTab,
    NewWindow,
    CloseActiveTab,
    ReopenClosedTab,
    NextTab,
    PrevTab,
    ActivateTabIndex(usize),
    ActivateLastTab,
    FocusAddress,
    Reload,
    GoBack,
    GoForward,
    ToggleFullscreen,
    ExitFullscreen,
    ToggleBookmark,
    OpenHistory,
    OpenBookmarks,
    ToggleBookmarkBar,
    OpenDownloads,
    OpenSettings,
    FindInPage,
    Print,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    ToggleMuteTab,
}

/// Match keyboard shortcuts when Slint/winit has focus.
pub fn match_winit_shortcut(key: &Key, mods: ModifiersState) -> Option<ShortcutAction> {
    let ctrl = mods.control_key();
    let shift = mods.shift_key();
    let alt = mods.alt_key();
    let super_key = mods.super_key();

    if super_key {
        return None;
    }

    match key {
        Key::Named(NamedKey::F5) if !ctrl && !alt && !shift => Some(ShortcutAction::Reload),
        Key::Named(NamedKey::F6) if !ctrl && !alt && !shift => Some(ShortcutAction::FocusAddress),
        Key::Named(NamedKey::F11) if !ctrl && !alt && !shift => {
            Some(ShortcutAction::ToggleFullscreen)
        }
        Key::Named(NamedKey::Tab) if ctrl && !alt && !shift => Some(ShortcutAction::NextTab),
        Key::Named(NamedKey::Tab) if ctrl && !alt && shift => Some(ShortcutAction::PrevTab),
        Key::Named(NamedKey::ArrowLeft) if alt && !ctrl && !shift => Some(ShortcutAction::GoBack),
        Key::Named(NamedKey::ArrowRight) if alt && !ctrl && !shift => {
            Some(ShortcutAction::GoForward)
        }
        Key::Character(ch) => {
            let lower = ch.to_ascii_lowercase();
            match lower.as_str() {
                "t" if ctrl && !alt && !shift => Some(ShortcutAction::NewTab),
                "n" if ctrl && !alt && !shift => Some(ShortcutAction::NewWindow),
                "t" if ctrl && !alt && shift => Some(ShortcutAction::ReopenClosedTab),
                "w" if ctrl && !alt && !shift => Some(ShortcutAction::CloseActiveTab),
                "l" if ctrl && !alt && !shift => Some(ShortcutAction::FocusAddress),
                "d" if ctrl && !alt && !shift => Some(ShortcutAction::ToggleBookmark),
                "d" if alt && !ctrl && !shift => Some(ShortcutAction::FocusAddress),
                "h" if ctrl && !alt && !shift => Some(ShortcutAction::OpenHistory),
                "o" if ctrl && !alt && shift => Some(ShortcutAction::OpenBookmarks),
                "b" if ctrl && !alt && shift => Some(ShortcutAction::ToggleBookmarkBar),
                "j" if ctrl && !alt && !shift => Some(ShortcutAction::OpenDownloads),
                "," if ctrl && !alt && !shift => Some(ShortcutAction::OpenSettings),
                "f" if ctrl && !alt && !shift => Some(ShortcutAction::FindInPage),
                "p" if ctrl && !alt && !shift => Some(ShortcutAction::Print),
                "+" | "=" if ctrl && !alt => Some(ShortcutAction::ZoomIn),
                "-" if ctrl && !alt && !shift => Some(ShortcutAction::ZoomOut),
                "0" if ctrl && !alt && !shift => Some(ShortcutAction::ZoomReset),
                "r" if ctrl && !alt && !shift => Some(ShortcutAction::Reload),
                "m" if ctrl && !alt && !shift => Some(ShortcutAction::ToggleMuteTab),
                "1" if ctrl && !alt && !shift => Some(ShortcutAction::ActivateTabIndex(0)),
                "2" if ctrl && !alt && !shift => Some(ShortcutAction::ActivateTabIndex(1)),
                "3" if ctrl && !alt && !shift => Some(ShortcutAction::ActivateTabIndex(2)),
                "4" if ctrl && !alt && !shift => Some(ShortcutAction::ActivateTabIndex(3)),
                "5" if ctrl && !alt && !shift => Some(ShortcutAction::ActivateTabIndex(4)),
                "6" if ctrl && !alt && !shift => Some(ShortcutAction::ActivateTabIndex(5)),
                "7" if ctrl && !alt && !shift => Some(ShortcutAction::ActivateTabIndex(6)),
                "8" if ctrl && !alt && !shift => Some(ShortcutAction::ActivateTabIndex(7)),
                "9" if ctrl && !alt && !shift => Some(ShortcutAction::ActivateLastTab),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Match Win32 virtual-key shortcuts from WebView2 `AcceleratorKeyPressed`.
/// Only browser shortcuts are returned; page shortcuts like Ctrl+C/V/A return `None`.
pub fn match_win32_shortcut(vk: u32, ctrl: bool, shift: bool, alt: bool) -> Option<ShortcutAction> {
    const VK_TAB: u32 = 0x09;
    const VK_LEFT: u32 = 0x25;
    const VK_RIGHT: u32 = 0x27;
    const VK_NUMPAD0: u32 = 0x60;
    const VK_ADD: u32 = 0x6B;
    const VK_SUBTRACT: u32 = 0x6D;
    const VK_F5: u32 = 0x74;
    const VK_F6: u32 = 0x75;
    const VK_F11: u32 = 0x7A;
    const VK_OEM_PLUS: u32 = 0xBB;
    const VK_OEM_COMMA: u32 = 0xBC;
    const VK_OEM_MINUS: u32 = 0xBD;

    match vk {
        VK_F5 if !ctrl && !alt && !shift => Some(ShortcutAction::Reload),
        VK_F6 if !ctrl && !alt && !shift => Some(ShortcutAction::FocusAddress),
        VK_F11 if !ctrl && !alt && !shift => Some(ShortcutAction::ToggleFullscreen),
        VK_TAB if ctrl && !alt && !shift => Some(ShortcutAction::NextTab),
        VK_TAB if ctrl && !alt && shift => Some(ShortcutAction::PrevTab),
        VK_LEFT if alt && !ctrl && !shift => Some(ShortcutAction::GoBack),
        VK_RIGHT if alt && !ctrl && !shift => Some(ShortcutAction::GoForward),
        VK_OEM_PLUS | VK_ADD if ctrl && !alt => Some(ShortcutAction::ZoomIn),
        VK_OEM_COMMA if ctrl && !alt && !shift => Some(ShortcutAction::OpenSettings),
        VK_OEM_MINUS | VK_SUBTRACT if ctrl && !alt && !shift => Some(ShortcutAction::ZoomOut),
        VK_NUMPAD0 if ctrl && !alt && !shift => Some(ShortcutAction::ZoomReset),
        b if b == u32::from(b'0') && ctrl && !alt && !shift => Some(ShortcutAction::ZoomReset),
        b if b == u32::from(b'T') && ctrl && !alt && !shift => Some(ShortcutAction::NewTab),
        b if b == u32::from(b'N') && ctrl && !alt && !shift => Some(ShortcutAction::NewWindow),
        b if b == u32::from(b'T') && ctrl && !alt && shift => Some(ShortcutAction::ReopenClosedTab),
        b if b == u32::from(b'W') && ctrl && !alt && !shift => Some(ShortcutAction::CloseActiveTab),
        b if b == u32::from(b'L') && ctrl && !alt && !shift => Some(ShortcutAction::FocusAddress),
        b if b == u32::from(b'D') && ctrl && !alt && !shift => Some(ShortcutAction::ToggleBookmark),
        b if b == u32::from(b'D') && alt && !ctrl && !shift => Some(ShortcutAction::FocusAddress),
        b if b == u32::from(b'H') && ctrl && !alt && !shift => Some(ShortcutAction::OpenHistory),
        b if b == u32::from(b'O') && ctrl && !alt && shift => Some(ShortcutAction::OpenBookmarks),
        b if b == u32::from(b'B') && ctrl && !alt && shift => {
            Some(ShortcutAction::ToggleBookmarkBar)
        }
        b if b == u32::from(b'J') && ctrl && !alt && !shift => Some(ShortcutAction::OpenDownloads),
        b if b == u32::from(b'F') && ctrl && !alt && !shift => Some(ShortcutAction::FindInPage),
        b if b == u32::from(b'P') && ctrl && !alt && !shift => Some(ShortcutAction::Print),
        b if b == u32::from(b'R') && ctrl && !alt && !shift => Some(ShortcutAction::Reload),
        b if b == u32::from(b'M') && ctrl && !alt && !shift => Some(ShortcutAction::ToggleMuteTab),
        b if (u32::from(b'1')..=u32::from(b'8')).contains(&b) && ctrl && !alt && !shift => {
            Some(ShortcutAction::ActivateTabIndex((b - u32::from(b'1')) as usize))
        }
        b if b == u32::from(b'9') && ctrl && !alt && !shift => {
            Some(ShortcutAction::ActivateLastTab)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_browser_shortcuts_match_and_page_shortcuts_pass_through() {
        assert_eq!(
            match_win32_shortcut(u32::from(b'T'), true, false, false),
            Some(ShortcutAction::NewTab)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'N'), true, false, false),
            Some(ShortcutAction::NewWindow)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'N'), true, true, false),
            None
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'N'), false, false, false),
            None
        );
        assert_eq!(
            match_winit_shortcut(&Key::Character("n".into()), ModifiersState::CONTROL),
            Some(ShortcutAction::NewWindow)
        );
        assert_eq!(
            match_winit_shortcut(&Key::Character("N".into()), ModifiersState::CONTROL),
            Some(ShortcutAction::NewWindow)
        );
        assert_eq!(
            match_winit_shortcut(&Key::Character("n".into()), ModifiersState::empty()),
            None
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'T'), true, true, false),
            Some(ShortcutAction::ReopenClosedTab)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'W'), true, false, false),
            Some(ShortcutAction::CloseActiveTab)
        );
        assert_eq!(
            match_win32_shortcut(0x09, true, false, false),
            Some(ShortcutAction::NextTab)
        );
        assert_eq!(
            match_win32_shortcut(0x09, true, true, false),
            Some(ShortcutAction::PrevTab)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'1'), true, false, false),
            Some(ShortcutAction::ActivateTabIndex(0))
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'8'), true, false, false),
            Some(ShortcutAction::ActivateTabIndex(7))
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'9'), true, false, false),
            Some(ShortcutAction::ActivateLastTab)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'L'), true, false, false),
            Some(ShortcutAction::FocusAddress)
        );
        assert_eq!(
            match_win32_shortcut(0x75, false, false, false),
            Some(ShortcutAction::FocusAddress)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'D'), false, false, true),
            Some(ShortcutAction::FocusAddress)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'R'), true, false, false),
            Some(ShortcutAction::Reload)
        );
        assert_eq!(
            match_win32_shortcut(0x74, false, false, false),
            Some(ShortcutAction::Reload)
        );
        assert_eq!(
            match_win32_shortcut(0x25, false, false, true),
            Some(ShortcutAction::GoBack)
        );
        assert_eq!(
            match_win32_shortcut(0x27, false, false, true),
            Some(ShortcutAction::GoForward)
        );
        assert_eq!(
            match_win32_shortcut(0x7A, false, false, false),
            Some(ShortcutAction::ToggleFullscreen)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'D'), true, false, false),
            Some(ShortcutAction::ToggleBookmark)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'H'), true, false, false),
            Some(ShortcutAction::OpenHistory)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'O'), true, true, false),
            Some(ShortcutAction::OpenBookmarks)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'B'), true, true, false),
            Some(ShortcutAction::ToggleBookmarkBar)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'J'), true, false, false),
            Some(ShortcutAction::OpenDownloads)
        );
        assert_eq!(
            match_win32_shortcut(0xBC, true, false, false),
            Some(ShortcutAction::OpenSettings)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'F'), true, false, false),
            Some(ShortcutAction::FindInPage)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'P'), true, false, false),
            Some(ShortcutAction::Print)
        );
        assert_eq!(
            match_win32_shortcut(0xBB, true, false, false),
            Some(ShortcutAction::ZoomIn)
        );
        assert_eq!(
            match_win32_shortcut(0xBB, true, true, false),
            Some(ShortcutAction::ZoomIn)
        );
        assert_eq!(
            match_win32_shortcut(0xBD, true, false, false),
            Some(ShortcutAction::ZoomOut)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'0'), true, false, false),
            Some(ShortcutAction::ZoomReset)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'M'), true, false, false),
            Some(ShortcutAction::ToggleMuteTab)
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'M'), true, true, false),
            None
        );
        assert_eq!(
            match_win32_shortcut(u32::from(b'M'), false, false, false),
            None
        );
        assert_eq!(
            match_winit_shortcut(&Key::Character("m".into()), ModifiersState::CONTROL),
            Some(ShortcutAction::ToggleMuteTab)
        );
        assert_eq!(
            match_winit_shortcut(&Key::Character("M".into()), ModifiersState::CONTROL),
            Some(ShortcutAction::ToggleMuteTab)
        );
        assert_eq!(
            match_winit_shortcut(&Key::Character("m".into()), ModifiersState::empty()),
            None
        );

        // Normal page shortcuts must NOT be intercepted.
        assert_eq!(match_win32_shortcut(u32::from(b'C'), true, false, false), None);
        assert_eq!(match_win32_shortcut(u32::from(b'V'), true, false, false), None);
        assert_eq!(match_win32_shortcut(u32::from(b'A'), true, false, false), None);
    }
}
