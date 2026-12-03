use ratatui::style::Color;

/// Colors of the interface, each named for the role it plays on screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    pub background: Color,
    pub sidebar: Color,
    /// Headers, hunk rows, and other surfaces raised above the background.
    pub panel: Color,
    pub border: Color,
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    /// Added-line counts and signs, approvals, and other good outcomes.
    pub positive: Color,
    /// Deleted-line counts and signs, errors, and requested changes.
    pub negative: Color,
    pub warning: Color,
    /// Background of the cursor row and of selected context lines.
    pub selected: Color,
    pub addition: Color,
    pub deletion: Color,
    pub selected_addition: Color,
    pub selected_deletion: Color,
    /// Background of a review comment card.
    pub comment: Color,
    /// Comment headers, links, and inline code.
    pub comment_accent: Color,
    /// Background of an unsent draft comment.
    pub draft: Color,
    pub code_background: Color,
    /// Background of the user's own messages in the AI chat.
    pub user_message: Color,
    /// Background of a range an agent marked for attention.
    pub mark: Color,
    pub search_match: Color,
    pub syntax: Syntax,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            background: Color::Rgb(24, 24, 23),
            sidebar: Color::Rgb(29, 29, 28),
            panel: Color::Rgb(37, 37, 35),
            border: Color::Rgb(58, 58, 54),
            text: Color::Rgb(218, 216, 207),
            muted: Color::Rgb(144, 144, 134),
            accent: Color::Rgb(221, 185, 126),
            positive: Color::Rgb(151, 189, 137),
            negative: Color::Rgb(218, 143, 132),
            warning: Color::Yellow,
            selected: Color::Rgb(62, 57, 46),
            addition: Color::Rgb(31, 49, 37),
            deletion: Color::Rgb(55, 34, 32),
            selected_addition: Color::Rgb(48, 74, 52),
            selected_deletion: Color::Rgb(83, 48, 43),
            comment: Color::Rgb(35, 36, 38),
            comment_accent: Color::Rgb(155, 174, 199),
            draft: Color::Rgb(44, 39, 29),
            code_background: Color::Rgb(32, 35, 39),
            user_message: Color::Rgb(47, 46, 42),
            mark: Color::Rgb(96, 76, 24),
            search_match: Color::Rgb(38, 79, 120),
            syntax: Syntax::default(),
        }
    }
}

/// Foregrounds of highlighted source code; comments use the theme's muted color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Syntax {
    pub string: Color,
    pub number: Color,
    pub keyword: Color,
    /// Identifiers that start with an uppercase letter.
    pub r#type: Color,
    /// Identifiers followed by a call.
    pub function: Color,
}

impl Default for Syntax {
    fn default() -> Self {
        Self {
            string: Color::Rgb(178, 194, 142),
            number: Color::Rgb(209, 164, 118),
            keyword: Color::Rgb(186, 164, 202),
            r#type: Color::Rgb(143, 185, 188),
            function: Color::Rgb(214, 192, 150),
        }
    }
}
