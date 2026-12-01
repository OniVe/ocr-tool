//! Page orientation requested by the user.
//!
//! The type is deliberately UI- and image-independent: the PDF renderer and
//! image preparation resolve [`Rotation::Auto`] to a concrete rotation, while
//! the CLI and GUI only carry the user's choice.

use std::fmt;
use std::str::FromStr;

/// Orientation applied to a page before it is sent to the OCR model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Rotation {
    /// Detect the orientation of every page (sideways scans get a 90°
    /// counterclockwise correction; upside-down pages are handled
    /// conservatively).
    #[default]
    Auto,
    /// Use the page as rendered.
    None,
    /// Rotate 90° counterclockwise (`--rotate left`).
    Ccw90,
    /// Rotate 90° clockwise (`--rotate right`).
    Cw90,
    /// Rotate 180° (`--rotate 180`).
    Half,
}

impl Rotation {
    /// Stable identifier used by the CLI, preferences and logs.
    pub fn as_str(self) -> &'static str {
        match self {
            Rotation::Auto => "auto",
            Rotation::None => "none",
            Rotation::Ccw90 => "left",
            Rotation::Cw90 => "right",
            Rotation::Half => "180",
        }
    }

    pub fn is_auto(self) -> bool {
        self == Rotation::Auto
    }

    /// Human-readable direction for log lines.
    pub fn description(self) -> &'static str {
        match self {
            Rotation::Auto => "auto",
            Rotation::None => "none",
            Rotation::Ccw90 => "90° counterclockwise",
            Rotation::Cw90 => "90° clockwise",
            Rotation::Half => "180°",
        }
    }
}

impl fmt::Display for Rotation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Rotation {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" | "detect" => Ok(Rotation::Auto),
            "none" | "no" | "off" | "0" | "0deg" => Ok(Rotation::None),
            "left" | "ccw" | "ccw90" | "90ccw" => Ok(Rotation::Ccw90),
            "right" | "cw" | "cw90" | "90cw" => Ok(Rotation::Cw90),
            "180" | "half" | "flip" | "upside-down" => Ok(Rotation::Half),
            other => Err(format!(
                "invalid rotation '{other}' (expected auto, none, left, right or 180; \
                 aliases ccw90 and cw90)"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_auto() {
        assert_eq!(Rotation::default(), Rotation::Auto);
        assert!(Rotation::default().is_auto());
    }

    #[test]
    fn canonical_values_parse() {
        assert_eq!("auto".parse::<Rotation>().unwrap(), Rotation::Auto);
        assert_eq!("none".parse::<Rotation>().unwrap(), Rotation::None);
        assert_eq!("left".parse::<Rotation>().unwrap(), Rotation::Ccw90);
        assert_eq!("right".parse::<Rotation>().unwrap(), Rotation::Cw90);
        assert_eq!("180".parse::<Rotation>().unwrap(), Rotation::Half);
    }

    #[test]
    fn aliases_and_case_are_accepted() {
        for value in ["ccw90", "CCW90", " ccw ", "90ccw"] {
            assert_eq!(
                value.parse::<Rotation>().unwrap(),
                Rotation::Ccw90,
                "{value}"
            );
        }
        for value in ["cw90", "CW90", " cw ", "90cw"] {
            assert_eq!(
                value.parse::<Rotation>().unwrap(),
                Rotation::Cw90,
                "{value}"
            );
        }
        for value in ["half", "flip", "upside-down", "0", "off"] {
            let expected = if value == "half" || value == "flip" || value == "upside-down" {
                Rotation::Half
            } else {
                Rotation::None
            };
            assert_eq!(value.parse::<Rotation>().unwrap(), expected, "{value}");
        }
        assert_eq!(" AUTO ".parse::<Rotation>().unwrap(), Rotation::Auto);
    }

    #[test]
    fn invalid_values_name_the_expected_set() {
        let error = "sideways".parse::<Rotation>().unwrap_err();
        assert!(
            error.contains("expected auto, none, left, right or 180"),
            "{error}"
        );
    }

    #[test]
    fn display_and_as_str_roundtrip() {
        for rotation in [
            Rotation::Auto,
            Rotation::None,
            Rotation::Ccw90,
            Rotation::Cw90,
            Rotation::Half,
        ] {
            assert_eq!(rotation.to_string().parse::<Rotation>().unwrap(), rotation);
            assert_eq!(rotation.as_str(), rotation.to_string());
        }
        assert_eq!(Rotation::Ccw90.description(), "90° counterclockwise");
        assert_eq!(Rotation::Cw90.description(), "90° clockwise");
    }
}
