//! GitHub Light / Dark (classic) colors for source, code blocks and diffs.
//! Keep editor surfaces aligned with Raku's own background surface.
use crate::highlight::TokenClass;
use gpui::{Hsla, rgb};
use raku_ui::theme::Theme;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CodeTheme {
    dark: bool,
    surface: Hsla,
}

impl CodeTheme {
    pub fn from_theme(theme: &Theme) -> Self {
        Self {
            dark: theme.is_dark,
            surface: theme.surface,
        }
    }

    fn color(self, light: u32, dark: u32) -> Hsla {
        rgb(if self.dark { dark } else { light }).into()
    }

    pub fn background(self) -> Hsla {
        self.surface
    }

    pub fn foreground(self) -> Hsla {
        self.color(0x24292e, 0xe1e4e8)
    }

    pub fn line_number(self) -> Hsla {
        self.color(0x8c959f, 0x6e7681)
    }

    pub fn active_line_number(self) -> Hsla {
        self.foreground()
    }

    pub fn diff_line_number(self) -> Hsla {
        self.color(0x57606a, 0x959da5)
    }

    pub fn comment(self) -> Hsla {
        self.color(0x6a737d, 0x8b949e)
    }

    pub fn active_line(self) -> Hsla {
        self.color(0xf6f8fa, 0x222222)
    }

    pub fn guide(self) -> Hsla {
        self.color(0xeaeef2, 0x2c2c2c)
    }

    pub fn caret(self) -> Hsla {
        self.color(0x0366d6, 0x79b8ff)
    }

    pub fn selection(self) -> Hsla {
        self.caret().opacity(if self.dark { 0.25 } else { 0.18 })
    }

    pub fn token(self, class: TokenClass) -> Hsla {
        match class {
            TokenClass::Keyword => self.color(0xd73a49, 0xf97583),
            TokenClass::Literal | TokenClass::Number | TokenClass::Builtin => {
                self.color(0x005cc5, 0x79b8ff)
            }
            TokenClass::String => self.color(0x032f62, 0x9ecbff),
            TokenClass::Comment => self.comment(),
            TokenClass::Type | TokenClass::Function => self.color(0x6f42c1, 0xb392f0),
            TokenClass::Meta => self.color(0xe36209, 0xffab70),
            TokenClass::Added => self.color(0x22863a, 0x85e89d),
            TokenClass::Removed => self.color(0xcb2431, 0xfdaeb7),
        }
    }

    /// Background of a changed line and the stronger wash behind edited text.
    pub fn addition(self) -> (Hsla, Hsla) {
        (
            self.color(0xe6f3e6, 0x203528),
            self.color(0xcde6ce, 0x2c5238),
        )
    }

    pub fn deletion(self) -> (Hsla, Hsla) {
        (
            self.color(0xfcebed, 0x3c2327),
            self.color(0xf7d0d7, 0x612b33),
        )
    }

    pub fn addition_bar(self) -> Hsla {
        self.color(0x28a745, 0x34d058)
    }

    pub fn deletion_bar(self) -> Hsla {
        self.color(0xcb2431, 0xea4a5a)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_colors_follow_appearance() {
        for (theme, bg, keyword, name, meta, comment, line_number, add_bar, del_bar) in [
            (
                Theme::light(),
                0xffffff,
                0xd73a49,
                0x6f42c1,
                0xe36209,
                0x6a737d,
                0x8c959f,
                0x28a745,
                0xcb2431,
            ),
            (
                Theme::dark(),
                0x1a1a1a,
                0xf97583,
                0xb392f0,
                0xffab70,
                0x8b949e,
                0x6e7681,
                0x34d058,
                0xea4a5a,
            ),
        ] {
            let code = CodeTheme::from_theme(&theme);
            assert_eq!(code.background(), theme.surface);
            assert_eq!(code.background(), Hsla::from(rgb(bg)));
            assert_eq!(code.token(TokenClass::Keyword), Hsla::from(rgb(keyword)));
            assert_eq!(code.token(TokenClass::Type), Hsla::from(rgb(name)));
            assert_eq!(code.token(TokenClass::Meta), Hsla::from(rgb(meta)));
            assert_eq!(code.token(TokenClass::Comment), Hsla::from(rgb(comment)));
            assert_eq!(code.line_number(), Hsla::from(rgb(line_number)));
            assert_eq!(code.active_line_number(), code.foreground());
            assert_ne!(code.comment(), code.line_number());
            assert_ne!(code.active_line_number(), code.line_number());
            assert_ne!(code.diff_line_number(), code.line_number());
            assert_eq!(
                code.token(TokenClass::Type),
                code.token(TokenClass::Function)
            );
            assert_ne!(
                code.token(TokenClass::Type),
                code.token(TokenClass::Builtin)
            );
            let (add_line, add_word) = code.addition();
            let (del_line, del_word) = code.deletion();
            assert_ne!(add_line, add_word);
            assert_ne!(del_line, del_word);
            assert_eq!(code.addition_bar(), Hsla::from(rgb(add_bar)));
            assert_eq!(code.deletion_bar(), Hsla::from(rgb(del_bar)));
        }
    }
}
