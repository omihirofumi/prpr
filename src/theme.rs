use ratatui::style::Color;
use serde::{Deserialize, Serialize, Serializer, ser::SerializeMap};

/// Declares a group of colors read from a configuration table whose keys are the field names.
///
/// A missing key keeps its default. Only values that differ from the defaults are written back, so
/// saving the settings leaves the file with the user's own choices and later changes to the
/// defaults still reach them.
macro_rules! palette {
    (
        $(#[$meta:meta])*
        pub struct $name:ident {
            $($(#[$field_meta:meta])* $field:ident: $kind:ty = $default:expr,)*
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
        #[serde(default, deny_unknown_fields)]
        pub struct $name {
            $($(#[$field_meta])* pub $field: $kind,)*
        }

        impl Default for $name {
            fn default() -> Self {
                Self { $($field: $default,)* }
            }
        }

        impl $name {
            pub fn is_default(&self) -> bool {
                *self == Self::default()
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                let defaults = Self::default();
                let mut map = serializer.serialize_map(None)?;
                $(
                    if self.$field != defaults.$field {
                        map.serialize_entry(stringify!($field).trim_start_matches("r#"), &self.$field)?;
                    }
                )*
                map.end()
            }
        }
    };
}

palette! {
    /// Colors of the interface, each named for the role it plays on screen.
    pub struct Theme {
        background: Color = Color::Rgb(24, 24, 23),
        /// Background of the header and tabs as well as the file sidebar.
        sidebar: Color = Color::Rgb(29, 29, 28),
        /// Headers, hunk rows, and other surfaces raised above the background.
        panel: Color = Color::Rgb(37, 37, 35),
        border: Color = Color::Rgb(58, 58, 54),
        text: Color = Color::Rgb(218, 216, 207),
        muted: Color = Color::Rgb(144, 144, 134),
        accent: Color = Color::Rgb(221, 185, 126),
        /// Added-line counts and signs, approvals, and other good outcomes.
        positive: Color = Color::Rgb(151, 189, 137),
        /// Deleted-line counts and signs, errors, and requested changes.
        negative: Color = Color::Rgb(218, 143, 132),
        warning: Color = Color::Yellow,
        /// Background of the cursor row, of selected context lines, and of the chosen item in lists.
        selected: Color = Color::Rgb(62, 57, 46),
        addition: Color = Color::Rgb(31, 49, 37),
        deletion: Color = Color::Rgb(55, 34, 32),
        selected_addition: Color = Color::Rgb(48, 74, 52),
        selected_deletion: Color = Color::Rgb(83, 48, 43),
        /// Background of a review comment card.
        comment: Color = Color::Rgb(35, 36, 38),
        /// Comment headers, links, and inline code.
        comment_accent: Color = Color::Rgb(155, 174, 199),
        /// Background of an unsent draft comment.
        draft: Color = Color::Rgb(44, 39, 29),
        code_background: Color = Color::Rgb(32, 35, 39),
        /// Background of the user's own messages in the AI chat.
        user_message: Color = Color::Rgb(47, 46, 42),
        /// Background of a range an agent marked for attention.
        mark: Color = Color::Rgb(96, 76, 24),
        search_match: Color = Color::Rgb(38, 79, 120),
        // TOML requires a table's own values to come before its sub-tables.
        syntax: Syntax = Syntax::default(),
    }
}

palette! {
    /// Foregrounds of highlighted source code; comments use the theme's muted color.
    pub struct Syntax {
        string: Color = Color::Rgb(178, 194, 142),
        number: Color = Color::Rgb(209, 164, 118),
        keyword: Color = Color::Rgb(186, 164, 202),
        /// Identifiers that start with an uppercase letter.
        r#type: Color = Color::Rgb(143, 185, 188),
        /// Identifiers followed by a call.
        function: Color = Color::Rgb(214, 192, 150),
    }
}
