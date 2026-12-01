//! The app's own icons (`[ui] icons`), one set per style. Every set is
//! single-colour text, so icons take theme colours and keep columns aligned;
//! colour emoji are left to user content (post bodies, Matrix reactions).

#[derive(Debug, PartialEq, Eq)]
pub struct Icons {
    pub like: &'static str,
    pub dislike: &'static str,
    pub repeat: &'static str,
    pub reply: &'static str,
    /// Restricted audience.
    pub lock: &'static str,
    pub public: &'static str,
    pub pin: &'static str,
    pub star: &'static str,
    pub dm: &'static str,
    pub new: &'static str,
    pub attach: &'static str,
    pub notebook: &'static str,
    pub image: &'static str,
    pub video: &'static str,
    pub audio: &'static str,
}

/// Unicode symbols most monospace fonts carry (the default).
pub const UNICODE: Icons = Icons {
    like: "▲",
    dislike: "▼",
    repeat: "↻",
    reply: "↩",
    lock: "⊘",
    public: "◎",
    pin: "⚲",
    star: "★",
    dm: "✉",
    new: "●",
    attach: "▤",
    notebook: "§",
    image: "▣",
    video: "▶",
    audio: "♪",
};

/// Nerd Font (Font Awesome range) pictograms; needs a Nerd Font.
pub const NERD: Icons = Icons {
    like: "\u{f087}",
    dislike: "\u{f088}",
    repeat: "\u{f079}",
    reply: "\u{f0e5}",
    lock: "\u{f023}",
    public: "\u{f0ac}",
    pin: "\u{f08d}",
    star: "\u{f005}",
    dm: "\u{f0e0}",
    new: "\u{f111}",
    attach: "\u{f0c6}",
    notebook: "\u{f02d}",
    image: "\u{f03e}",
    video: "\u{f03d}",
    audio: "\u{f001}",
};

/// Plain words and ASCII, for fonts with neither.
pub const TEXT: Icons = Icons {
    like: "+",
    dislike: "-",
    repeat: "rt",
    reply: "re",
    lock: "private",
    public: "public",
    pin: "pinned",
    star: "*",
    dm: "dm",
    new: "new",
    attach: "@",
    notebook: "in",
    image: "#",
    video: ">",
    audio: "~",
};
