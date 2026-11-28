//! Tolerant BBCode parser: never fails, never loses text.
//!
//! - An unclosed tag is closed at the end of its parent.
//! - A closing tag with no matching open tag stays as literal text.
//! - A closing tag that matches an outer tag also closes the tags inside it.
//! - `[` that doesn't start a well-formed tag is literal text (`a[0]`, `[ x ]`).
//! - Raw tags keep their content unparsed (`[code]`, `[img]`, `[nobb]`…).

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Node {
    Text(String),
    Tag(Tag),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Tag {
    /// Lowercase name, e.g. `url`, `*`, `observer.name`, `event-start`.
    pub name: String,
    /// The `=value` part, unquoted (`[url=https://x]` → `https://x`).
    pub arg: String,
    /// `key='value'` pairs (`[share author='A' link='…']`).
    pub attrs: Vec<(String, String)>,
    pub children: Vec<Node>,
}

impl Tag {
    pub fn attr(&self, key: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// Content is kept as one unparsed text child.
const RAW: &[&str] = &[
    "code",
    "pre",
    "nobb",
    "noparse",
    "img",
    "zmg",
    "video",
    "zvideo",
    "audio",
    "zaudio",
    "crypt",
    "attachment",
    "map",
    "embed",
];
/// Never have content or a closing tag.
const VOID: &[&str] = &["*", "hr", "br", "baseurl", "sitename"];
/// Longest tag (with attributes) we look for; `[share]` attributes can be long.
const MAX_TAG_LEN: usize = 4096;

fn is_void(name: &str) -> bool {
    VOID.contains(&name) || name.starts_with("observer.")
}

fn valid_name(name: &str) -> bool {
    name == "*"
        || (name.starts_with(|c: char| c.is_ascii_alphabetic())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
}

pub fn parse(src: &str) -> Vec<Node> {
    // Stack of open tags; the bottom entry is the root.
    let mut stack: Vec<Tag> = vec![Tag::default()];
    let mut rest = src;
    let mut text = String::new();

    let flush = |stack: &mut Vec<Tag>, text: &mut String| {
        if !text.is_empty() {
            let top = stack.last_mut().expect("root");
            push_text(&mut top.children, std::mem::take(text));
        }
    };

    while let Some(open) = rest.find('[') {
        text.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let close = after
            .char_indices()
            .take_while(|&(i, c)| i < MAX_TAG_LEN && c != '[')
            .find(|&(_, c)| c == ']')
            .map(|(i, _)| i);
        let Some(close) = close else {
            text.push('[');
            rest = after;
            continue;
        };
        let inner = &after[..close];
        let next = &after[close + 1..];

        if let Some(name) = inner.strip_prefix('/') {
            let name = name.trim().to_ascii_lowercase();
            // Close up to the nearest open tag of that name, if any.
            match stack
                .iter()
                .rposition(|t| t.name == name)
                .filter(|&i| i > 0)
            {
                Some(i) => {
                    flush(&mut stack, &mut text);
                    while stack.len() > i {
                        let t = stack.pop().expect("non-root");
                        stack.last_mut().expect("root").children.push(Node::Tag(t));
                    }
                }
                None => {
                    text.push('[');
                    text.push_str(inner);
                    text.push(']');
                }
            }
            rest = next;
            continue;
        }

        let Some(mut tag) = parse_open(inner) else {
            text.push('[');
            rest = after;
            continue;
        };
        flush(&mut stack, &mut text);
        if is_void(&tag.name) {
            stack
                .last_mut()
                .expect("root")
                .children
                .push(Node::Tag(tag));
            rest = next;
        } else if RAW.contains(&tag.name.as_str()) {
            let end = format!("[/{}]", tag.name);
            let (content, tail) = match find_ci(next, &end) {
                Some(i) => (&next[..i], &next[i + end.len()..]),
                None => (next, ""),
            };
            if !content.is_empty() {
                tag.children.push(Node::Text(content.to_owned()));
            }
            stack
                .last_mut()
                .expect("root")
                .children
                .push(Node::Tag(tag));
            rest = tail;
        } else {
            stack.push(tag);
            rest = next;
        }
    }
    text.push_str(rest);
    flush(&mut stack, &mut text);
    while stack.len() > 1 {
        let t = stack.pop().expect("non-root");
        stack.last_mut().expect("root").children.push(Node::Tag(t));
    }
    stack.pop().expect("root").children
}

fn push_text(children: &mut Vec<Node>, s: String) {
    if let Some(Node::Text(prev)) = children.last_mut() {
        prev.push_str(&s);
    } else {
        children.push(Node::Text(s));
    }
}

/// `name`, `name=value`, `name="v a l"`, `name key='v' key2="w"`.
fn parse_open(inner: &str) -> Option<Tag> {
    // Hubzilla stores tag arguments HTML-escaped (`alt=&quot;x&quot;`, `&amp;` in URLs).
    let decoded = crate::layout::decode_entities(inner);
    let inner = decoded.as_str();
    let end = inner.find(['=', ' ']).unwrap_or(inner.len());
    let name = inner[..end].to_ascii_lowercase();
    if !valid_name(&name) {
        return None;
    }
    let mut tag = Tag {
        name,
        ..Default::default()
    };
    let rest = &inner[end..];
    if let Some(v) = rest.strip_prefix('=') {
        tag.arg = unquote(v.trim()).to_owned();
    } else {
        tag.attrs = parse_attrs(rest);
    }
    Some(tag)
}

fn unquote(s: &str) -> &str {
    for q in ['"', '\''] {
        if let Some(inner) = s.strip_prefix(q).and_then(|x| x.strip_suffix(q)) {
            return inner;
        }
    }
    s
}

fn parse_attrs(mut s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    loop {
        s = s.trim_start();
        let Some(eq) = s.find('=') else { break };
        let key = s[..eq].trim().to_ascii_lowercase();
        let v = &s[eq + 1..];
        let (value, rest) = match v.chars().next() {
            Some(q @ ('"' | '\'')) => match v[1..].find(q) {
                Some(i) => (&v[1..1 + i], &v[2 + i..]),
                None => (&v[1..], ""),
            },
            _ => {
                let e = v.find(' ').unwrap_or(v.len());
                (&v[..e], &v[e..])
            }
        };
        out.push((key, value.to_owned()));
        s = rest;
    }
    out
}

/// ASCII case-insensitive find (tag names are ASCII, so byte offsets stay valid).
fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    (0..=h.len().checked_sub(n.len())?).find(|&i| h[i..i + n.len()].eq_ignore_ascii_case(n))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Node {
        Node::Text(s.into())
    }
    fn tag(name: &str, arg: &str, children: Vec<Node>) -> Node {
        Node::Tag(Tag {
            name: name.into(),
            arg: arg.into(),
            attrs: vec![],
            children,
        })
    }

    #[test]
    fn nesting_args_and_case() {
        assert_eq!(
            parse("a [B]bold [i]both[/i][/b] [url=\"https://x\"]x[/URL]"),
            vec![
                t("a "),
                tag("b", "", vec![t("bold "), tag("i", "", vec![t("both")])]),
                t(" "),
                tag("url", "https://x", vec![t("x")]),
            ]
        );
    }

    #[test]
    fn tolerant_of_broken_markup() {
        // Unclosed tag: closed at the end, text kept.
        assert_eq!(parse("[b]open"), vec![tag("b", "", vec![t("open")])]);
        // Stray close: literal.
        assert_eq!(parse("x[/b]y"), vec![t("x[/b]y")]);
        // Close of an outer tag closes the inner one too.
        assert_eq!(
            parse("[quote][b]q[/quote]after"),
            vec![
                tag("quote", "", vec![tag("b", "", vec![t("q")])]),
                t("after")
            ]
        );
        // Not tags.
        assert_eq!(parse("a[0] [ x ] [b"), vec![t("a[0] [ x ] [b")]);
        assert_eq!(parse("[[b]x[/b]"), vec![t("["), tag("b", "", vec![t("x")])]);
    }

    #[test]
    fn raw_void_and_attrs() {
        assert_eq!(
            parse("[code][b]not bold[/b][/CODE]"),
            vec![tag("code", "", vec![t("[b]not bold[/b]")])]
        );
        assert_eq!(
            parse("[list][*]a[*]b[/list]"),
            vec![tag(
                "list",
                "",
                vec![tag("*", "", vec![]), t("a"), tag("*", "", vec![]), t("b")]
            )]
        );
        let Node::Tag(share) = &parse("[share author='A B' profile=\"p\" link=l]c[/share]")[0]
        else {
            panic!()
        };
        assert_eq!(share.attr("author"), Some("A B"));
        assert_eq!(share.attr("profile"), Some("p"));
        assert_eq!(share.attr("link"), Some("l"));
        let Node::Tag(img) = &parse("[zmg width='4' alt=&quot;a b&quot;]u[/zmg]")[0] else {
            panic!()
        };
        assert_eq!(img.attr("alt"), Some("a b"));
        // Unclosed raw tag swallows the rest rather than parsing it.
        assert_eq!(
            parse("[code]x [b]y"),
            vec![tag("code", "", vec![t("x [b]y")])]
        );
        assert_eq!(
            parse("[observer.name]"),
            vec![tag("observer.name", "", vec![])]
        );
    }
}
