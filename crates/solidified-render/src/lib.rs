//! BBCode to ratatui text, theme palettes.

pub mod icons;
pub mod layout;
pub mod parse;
pub mod theme;

pub use icons::Icons;
pub use layout::{
    Media, MediaKind, Options, Rendered, Styles, decode_entities, html_to_text, media_urls, render,
};
pub use theme::{ColorMode, Palette, Theme, builtin_names};

/// BBCode → plain text for previews: tags removed, images shown as `[image]`,
/// `[nobb]`/`[code]` contents kept verbatim.
///
/// ponytail: stopgap for the read-only feed; the styled renderer (delivery step 5,
/// reference `spa/packages/spa-core/src/lib/bbcode.ts`) replaces it.
pub fn plain_text(bbcode: &str) -> String {
    let mut out = String::with_capacity(bbcode.len());
    let mut rest = bbcode;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after = &rest[open..];
        let Some(close) = after.find(']') else {
            out.push_str(after);
            return out;
        };
        let tag = &after[1..close];
        let name = tag
            .trim_start_matches('/')
            .split(['=', ' '])
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        // A tag name starts with a letter (so `a[0]` stays text); `[*]` is the list bullet.
        let known = name == "*"
            || (name.starts_with(|c: char| c.is_ascii_alphabetic())
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
        rest = &after[close + 1..];
        if !known {
            out.push('[');
            rest = &after[1..];
            continue;
        }
        if tag.starts_with('/') {
            continue;
        }
        match name.as_str() {
            // Contents are not text, or not BBCode.
            "img" | "zmg" | "nobb" | "code" | "attachment" => {
                let end = format!("[/{name}]");
                let (inner, tail) = match find_ci(rest, &end) {
                    Some(i) => (&rest[..i], &rest[i + end.len()..]),
                    None => (rest, ""),
                };
                match name.as_str() {
                    "nobb" | "code" => out.push_str(inner),
                    "attachment" => out.push_str("[attachment]"),
                    _ => out.push_str("[image]"),
                }
                rest = tail;
            }
            "br" => out.push('\n'),
            "*" | "li" => out.push_str("\n• "),
            _ => {}
        }
    }
    out.push_str(rest);
    out
}

fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    haystack
        .to_ascii_lowercase()
        .find(&needle.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::plain_text;

    #[test]
    fn strips_tags_and_keeps_text() {
        let t = |s| plain_text(s);
        assert_eq!(t("[b]bold[/b] and [i]it[/i]"), "bold and it");
        assert_eq!(t("a [url=https://x.org]link[/url]"), "a link");
        assert_eq!(t("[zrl=https://x]me[/zrl]"), "me");
        assert_eq!(
            t("pic [zmg=200x100]https://x/p.jpg[/zmg] end"),
            "pic [image] end"
        );
        assert_eq!(t("[IMG]https://x/p.jpg[/IMG]"), "[image]");
        assert_eq!(t("[nobb][b]literal[/b][/nobb]"), "[b]literal[/b]");
        assert_eq!(t("[code]if a[0] {}[/code]"), "if a[0] {}");
        assert_eq!(t("array[0] and [ x ]"), "array[0] and [ x ]");
        assert_eq!(t("unclosed [b"), "unclosed [b");
        assert_eq!(t("[summary]s[/summary]rest"), "srest");
        assert_eq!(t("[list][*]one[*]two[/list]"), "\n• one\n• two");
        assert_eq!(t("ünïcode [b]ök[/b]"), "ünïcode ök");
    }
}
