use crate::term::BufWrite as _;
use alloc::string::String;

/// Represents a foreground or background color for cells.
#[derive(Eq, PartialEq, Debug, Copy, Clone, Default)]
pub enum Color {
    /// The default terminal color.
    #[default]
    Default,

    /// An indexed terminal color.
    Idx(u8),

    /// An RGB terminal color. The parameters are (red, green, blue).
    Rgb(u8, u8, u8),
}

const TEXT_MODE_INTENSITY: u8 = 0b0000_0011;
const TEXT_MODE_BOLD: u8 = 0b0000_0001;
const TEXT_MODE_DIM: u8 = 0b0000_0010;
const TEXT_MODE_ITALIC: u8 = 0b0000_0100;
const TEXT_MODE_UNDERLINE: u8 = 0b0000_1000;
const TEXT_MODE_INVERSE: u8 = 0b0001_0000;

/// Compact 1-byte-aligned hyperlink table identifier (`0` means no hyperlink).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct HyperlinkId([u8; 2]);

impl HyperlinkId {
    pub const NONE: Self = Self([0, 0]);

    pub const fn new(id: u16) -> Self {
        Self(id.to_ne_bytes())
    }

    pub const fn get(self) -> u16 {
        u16::from_ne_bytes(self.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Attrs {
    pub fgcolor: Color,
    pub bgcolor: Color,
    pub mode: u8,
    pub hyperlink: HyperlinkId,
}

impl Default for Attrs {
    fn default() -> Self {
        Self::new()
    }
}

impl Attrs {
    pub const fn new() -> Self {
        Self {
            fgcolor: Color::Default,
            bgcolor: Color::Default,
            mode: 0,
            hyperlink: HyperlinkId::NONE,
        }
    }

    pub fn sgr_eq(&self, other: &Self) -> bool {
        self.fgcolor == other.fgcolor && self.bgcolor == other.bgcolor && self.mode == other.mode
    }

    pub fn sgr_is_default(&self) -> bool {
        self.fgcolor == Color::Default && self.bgcolor == Color::Default && self.mode == 0
    }

    pub fn reset_sgr(&mut self) {
        self.fgcolor = Color::Default;
        self.bgcolor = Color::Default;
        self.mode = 0;
    }

    pub const fn without_hyperlink(mut self) -> Self {
        self.hyperlink = HyperlinkId::NONE;
        self
    }

    pub fn bold(&self) -> bool {
        self.mode & TEXT_MODE_BOLD != 0
    }

    pub fn dim(&self) -> bool {
        self.mode & TEXT_MODE_DIM != 0
    }

    fn intensity(&self) -> u8 {
        self.mode & TEXT_MODE_INTENSITY
    }

    pub fn set_bold(&mut self) {
        self.mode &= !TEXT_MODE_INTENSITY;
        self.mode |= TEXT_MODE_BOLD;
    }

    pub fn set_dim(&mut self) {
        self.mode &= !TEXT_MODE_INTENSITY;
        self.mode |= TEXT_MODE_DIM;
    }

    pub fn set_normal_intensity(&mut self) {
        self.mode &= !TEXT_MODE_INTENSITY;
    }

    pub fn italic(&self) -> bool {
        self.mode & TEXT_MODE_ITALIC != 0
    }

    pub fn set_italic(&mut self, italic: bool) {
        if italic {
            self.mode |= TEXT_MODE_ITALIC;
        } else {
            self.mode &= !TEXT_MODE_ITALIC;
        }
    }

    pub fn underline(&self) -> bool {
        self.mode & TEXT_MODE_UNDERLINE != 0
    }

    pub fn set_underline(&mut self, underline: bool) {
        if underline {
            self.mode |= TEXT_MODE_UNDERLINE;
        } else {
            self.mode &= !TEXT_MODE_UNDERLINE;
        }
    }

    pub fn inverse(&self) -> bool {
        self.mode & TEXT_MODE_INVERSE != 0
    }

    pub fn set_inverse(&mut self, inverse: bool) {
        if inverse {
            self.mode |= TEXT_MODE_INVERSE;
        } else {
            self.mode &= !TEXT_MODE_INVERSE;
        }
    }

    pub fn write_escape_code_diff(
        &self,
        contents: &mut String,
        other: &Self,
        hyperlinks: &crate::hyperlink::HyperlinkTable,
    ) {
        self.write_escape_code_diff_fmt(contents, other, hyperlinks)
            .expect("writing to a String cannot fail");
    }

    pub fn write_escape_code_diff_fmt(
        &self,
        writer: &mut impl alloc::fmt::Write,
        other: &Self,
        hyperlinks: &crate::hyperlink::HyperlinkTable,
    ) -> alloc::fmt::Result {
        if !self.sgr_eq(other) {
            if self.sgr_is_default() {
                crate::term::ClearAttrs.write_fmt(writer)?;
            } else {
                let attrs = crate::term::Attrs::default();

                let attrs = if self.fgcolor == other.fgcolor {
                    attrs
                } else {
                    attrs.fgcolor(self.fgcolor)
                };
                let attrs = if self.bgcolor == other.bgcolor {
                    attrs
                } else {
                    attrs.bgcolor(self.bgcolor)
                };
                let attrs = if self.intensity() == other.intensity() {
                    attrs
                } else {
                    attrs.intensity(match self.intensity() {
                        0 => crate::term::Intensity::Normal,
                        TEXT_MODE_BOLD => crate::term::Intensity::Bold,
                        TEXT_MODE_DIM => crate::term::Intensity::Dim,
                        _ => unreachable!(),
                    })
                };
                let attrs = if self.italic() == other.italic() {
                    attrs
                } else {
                    attrs.italic(self.italic())
                };
                let attrs = if self.underline() == other.underline() {
                    attrs
                } else {
                    attrs.underline(self.underline())
                };
                let attrs = if self.inverse() == other.inverse() {
                    attrs
                } else {
                    attrs.inverse(self.inverse())
                };

                attrs.write_fmt(writer)?;
            }
        }

        if self.hyperlink != other.hyperlink {
            if self.hyperlink == HyperlinkId::NONE {
                crate::term::CloseHyperlink.write_fmt(writer)?;
            } else if let Some(link) = hyperlinks.get(self.hyperlink.get()) {
                crate::term::OpenHyperlink::new(link).write_fmt(writer)?;
            } else if other.hyperlink != HyperlinkId::NONE {
                crate::term::CloseHyperlink.write_fmt(writer)?;
            }
        }

        Ok(())
    }
}
