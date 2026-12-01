//! Post body → wrapped, styled ratatui lines.
//!
//! Tag coverage follows the web SPA's `spa/packages/spa-core/src/lib/bbcode.ts`;
//! anything terminal-meaningless (fonts, sizes, alignment) keeps its text and
//! drops the styling, and unknown tags degrade to their content.

use ratatui_core::style::{Color, Modifier, Style};
use ratatui_core::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::parse::{Node, Tag, parse};

/// Styles for each element. `Default` uses modifiers only, so it is readable
/// with `NO_COLOR`; themes add colours on top.
#[derive(Debug, Clone, PartialEq)]
pub struct Styles {
    pub text: Style,
    pub link: Style,
    pub code: Style,
    pub quote: Style,
    pub heading: Style,
    pub mark: Style,
    pub dim: Style,
    pub media: Style,
    /// The app's icons (`[ui] icons`).
    pub icons: &'static crate::Icons,
}

impl Default for Styles {
    fn default() -> Self {
        Self {
            text: Style::new(),
            link: Style::new().add_modifier(Modifier::UNDERLINED),
            code: Style::new(),
            quote: Style::new().add_modifier(Modifier::DIM),
            heading: Style::new().add_modifier(Modifier::BOLD),
            mark: Style::new().add_modifier(Modifier::REVERSED),
            dim: Style::new().add_modifier(Modifier::DIM),
            media: Style::new().add_modifier(Modifier::BOLD),
            icons: &crate::icons::UNICODE,
        }
    }
}

pub struct Options<'a> {
    /// Columns available for the text.
    pub width: u16,
    /// Show spoiler and below-the-summary content.
    pub reveal: bool,
    pub styles: &'a Styles,
    /// Honour `[color=…]` (off with `NO_COLOR`).
    pub colors: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Audio,
}

/// An image/video/audio placeholder line, for inline image rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    pub kind: MediaKind,
    pub url: String,
    pub alt: String,
    /// Index into `Rendered::lines` of the placeholder.
    pub line: usize,
    /// Declared size (`[zmg=640x480]`), if any.
    pub size: Option<(u32, u32)>,
}

#[derive(Debug, Clone, Default)]
pub struct Rendered {
    pub lines: Vec<Line<'static>>,
    /// Openable links, numbered from 1 in the text as `[n]`.
    pub links: Vec<String>,
    pub media: Vec<Media>,
    /// Content was hidden (spoiler / read-more); rendering with `reveal` shows it.
    pub has_hidden: bool,
}

/// Renders a body in its authoring format (API-ASSUMPTIONS §5).
pub fn render(body: &str, mimetype: &str, opts: &Options) -> Rendered {
    let mut ctx = Ctx::new(opts);
    match mimetype {
        // `#^[url]` is Hubzilla's "source link" marker; the link alone reads fine.
        "" | "text/bbcode" => ctx.document(&parse(&body.replace("#^[", "["))),
        "text/html" => ctx.text(&html_to_text(body)),
        // Markdown is converted to BBCode at save time (Item.php), so this is
        // rare; plain text reads fine.
        _ => ctx.text(body),
    }
    ctx.flush();
    ctx.out
}

struct Block {
    first: Vec<Span<'static>>,
    rest: Vec<Span<'static>>,
    used: bool,
}

enum Tok {
    Word(String, Style),
    Space(Style),
    Break,
}

struct Ctx<'a> {
    o: &'a Options<'a>,
    out: Rendered,
    blocks: Vec<Block>,
    styles: Vec<Style>,
    para: Vec<(String, Style)>,
    /// Drop one leading newline of the next text (after a block boundary).
    trim_next: bool,
    /// The last emitted line was blank (or nothing was emitted yet).
    last_blank: bool,
    /// A block just ended: separate it from the next content by a blank line.
    gap_after: bool,
}

impl<'a> Ctx<'a> {
    fn new(o: &'a Options<'a>) -> Self {
        Self {
            o,
            out: Rendered::default(),
            blocks: Vec::new(),
            styles: vec![o.styles.text],
            para: Vec::new(),
            trim_next: true,
            last_blank: true,
            gap_after: false,
        }
    }

    fn style(&self) -> Style {
        self.styles
            .iter()
            .fold(Style::new(), |acc, s| acc.patch(*s))
    }

    fn text(&mut self, s: &str) {
        let s = if std::mem::take(&mut self.trim_next) {
            s.strip_prefix("\r\n")
                .or_else(|| s.strip_prefix('\n'))
                .unwrap_or(s)
        } else {
            s
        };
        if !s.is_empty() {
            let style = self.style();
            self.para.push((s.replace('\r', ""), style));
        }
    }

    fn with_style(&mut self, style: Style, children: &[Node]) {
        self.styles.push(style);
        self.nodes(children);
        self.styles.pop();
    }

    fn prefix_width(&self) -> usize {
        self.blocks
            .iter()
            .map(|b| {
                let spans = if b.used { &b.rest } else { &b.first };
                spans.iter().map(|s| s.content.width()).sum::<usize>()
            })
            .sum()
    }

    fn avail(&self) -> usize {
        (self.o.width as usize)
            .saturating_sub(self.prefix_width())
            .max(8)
    }

    fn emit(&mut self, mut spans: Vec<Span<'static>>) {
        let blank = spans.is_empty();
        if std::mem::take(&mut self.gap_after) && !blank && !self.last_blank {
            self.emit_gap();
        }
        self.last_blank = blank;
        let mut line: Vec<Span<'static>> = Vec::new();
        for b in &mut self.blocks {
            line.extend(if b.used {
                b.rest.clone()
            } else {
                b.first.clone()
            });
            b.used = true;
        }
        line.append(&mut spans);
        self.out.lines.push(Line::from(merge(line)));
    }

    /// A blank separator line. Blocks keep their bars; a list bullet not shown
    /// yet is not consumed, it stays pending for the item's first line.
    fn emit_gap(&mut self) {
        let line: Vec<Span<'static>> = self
            .blocks
            .iter()
            .filter(|b| b.used)
            .flat_map(|b| b.rest.clone())
            .filter(|s| !s.content.trim().is_empty())
            .collect();
        let mut line = merge(line);
        if let Some(last) = line.last_mut() {
            *last = Span::styled(last.content.trim_end().to_owned(), last.style);
        }
        self.out.lines.push(Line::from(line));
        self.last_blank = true;
    }

    /// Ensures a blank line before a block element (not at the very start).
    fn gap_before(&mut self) {
        self.flush();
        self.gap_after = false;
        if !self.last_blank {
            self.emit_gap();
        }
    }

    /// Wraps and emits the pending paragraph.
    fn flush(&mut self) {
        let mut para = std::mem::take(&mut self.para);
        // A newline right before a block boundary is markup layout, not a blank line.
        if let Some((last, _)) = para.last_mut()
            && last.ends_with('\n')
        {
            last.pop();
        }
        if para.iter().all(|(s, _)| s.is_empty()) {
            return;
        }
        let mut toks = Vec::new();
        for (s, style) in &para {
            tokenize(s, *style, &mut toks);
        }
        let mut line: Vec<Span<'static>> = Vec::new();
        let mut w = 0usize;
        let mut space: Option<Style> = None;
        for tok in toks {
            let avail = self.avail();
            match tok {
                Tok::Break => {
                    self.emit(std::mem::take(&mut line));
                    w = 0;
                    space = None;
                }
                Tok::Space(st) => {
                    if w > 0 {
                        space = Some(st);
                    }
                }
                Tok::Word(word, st) => {
                    let ww = word.width();
                    let gap = usize::from(space.is_some() && w > 0);
                    if w > 0 && w + gap + ww > avail {
                        self.emit(std::mem::take(&mut line));
                        w = 0;
                        space = None;
                    }
                    if let Some(sst) = space.take().filter(|_| w > 0) {
                        line.push(Span::styled(" ", sst));
                        w += 1;
                    }
                    if ww <= avail.saturating_sub(w) {
                        line.push(Span::styled(word, st));
                        w += ww;
                    } else {
                        // Longer than a line (URLs): split by character.
                        for c in word.chars() {
                            let cw = c.width().unwrap_or(0);
                            if w + cw > self.avail() && w > 0 {
                                self.emit(std::mem::take(&mut line));
                                w = 0;
                            }
                            line.push(Span::styled(c.to_string(), st));
                            w += cw;
                        }
                    }
                }
            }
        }
        if !line.is_empty() {
            self.emit(line);
        }
    }

    fn push_block(&mut self, first: Vec<Span<'static>>, rest: Vec<Span<'static>>) {
        self.flush();
        self.blocks.push(Block {
            first,
            rest,
            used: false,
        });
        self.trim_next = true;
    }

    fn pop_block(&mut self) {
        self.flush();
        self.blocks.pop();
        self.trim_next = true;
    }

    /// A paragraph-level element (`[center]`, headings…): own lines, no prefix.
    fn block_break(&mut self) {
        self.flush();
        self.trim_next = true;
    }

    fn link(&mut self, href: &str) -> Option<usize> {
        let href = href.trim();
        let openable = ["http://", "https://", "mailto:"].iter().any(|p| {
            href.len() > p.len()
                && href
                    .get(..p.len())
                    .is_some_and(|h| h.eq_ignore_ascii_case(p))
        });
        if !openable {
            return None;
        }
        Some(match self.out.links.iter().position(|l| l == href) {
            Some(i) => i + 1,
            None => {
                self.out.links.push(href.to_owned());
                self.out.links.len()
            }
        })
    }

    fn marker(&mut self, n: Option<usize>) {
        if let Some(n) = n {
            self.styles.push(self.o.styles.dim);
            self.text(&format!("[{n}]"));
            self.styles.pop();
        }
    }

    fn document(&mut self, nodes: &[Node]) {
        // Hubzilla's [summary]: shown first, the rest behind "read more".
        let first = nodes.iter().position(|n| match n {
            Node::Text(t) => !t.trim().is_empty(),
            Node::Tag(_) => true,
        });
        if let Some(i) = first
            && let Node::Tag(t) = &nodes[i]
            && t.name == "summary"
        {
            self.with_style(self.o.styles.heading, &t.children);
            let rest = &nodes[i + 1..];
            if rest
                .iter()
                .any(|n| !matches!(n, Node::Text(t) if t.trim().is_empty()))
            {
                if self.o.reveal {
                    self.block_break();
                    self.nodes(rest);
                } else {
                    self.hidden("▸ read more");
                }
            }
            return;
        }
        self.nodes(nodes);
    }

    fn hidden(&mut self, label: &str) {
        self.out.has_hidden = true;
        self.gap_before();
        self.styles.push(self.o.styles.dim);
        self.text(&format!("{label} (v to show)"));
        self.styles.pop();
        self.block_break();
        self.gap_after = true;
    }

    fn nodes(&mut self, nodes: &[Node]) {
        for n in nodes {
            match n {
                Node::Text(s) => self.text(&decode_entities(s)),
                Node::Tag(t) => self.tag(t),
            }
        }
    }

    fn tag(&mut self, t: &Tag) {
        let st = self.o.styles.clone();
        match t.name.as_str() {
            "b" | "strong" => {
                self.with_style(Style::new().add_modifier(Modifier::BOLD), &t.children)
            }
            "i" | "em" => self.with_style(Style::new().add_modifier(Modifier::ITALIC), &t.children),
            "u" => self.with_style(Style::new().add_modifier(Modifier::UNDERLINED), &t.children),
            "s" | "strike" | "del" => self.with_style(
                Style::new().add_modifier(Modifier::CROSSED_OUT),
                &t.children,
            ),
            "mark" | "hl" => self.with_style(st.mark, &t.children),
            "color" => match parse_color(&t.arg).filter(|_| self.o.colors) {
                Some(c) => self.with_style(Style::new().fg(c), &t.children),
                None => self.nodes(&t.children),
            },
            "url" | "zrl" | "mail" | "embed" => {
                let text = flatten(&t.children);
                let href = match (t.name.as_str(), t.arg.is_empty()) {
                    ("mail", true) => format!("mailto:{text}"),
                    ("mail", false) => format!("mailto:{}", t.arg),
                    (_, true) => text.clone(),
                    (_, false) => t.arg.clone(),
                };
                let n = self.link(&href);
                if t.children.is_empty() {
                    self.with_style(st.link, &[Node::Text(href)]);
                } else {
                    self.with_style(st.link, &t.children);
                }
                self.marker(n);
            }
            "img" | "zmg" => self.media(MediaKind::Image, t),
            "video" | "zvideo" => self.media(MediaKind::Video, t),
            "audio" | "zaudio" => self.media(MediaKind::Audio, t),
            "quote" => {
                self.gap_before();
                let bar = vec![Span::styled("│ ", st.quote)];
                self.push_block(bar.clone(), bar);
                if !t.arg.is_empty() {
                    self.with_style(st.dim, &[Node::Text(format!("{} wrote:\n", t.arg))]);
                    self.trim_next = false;
                }
                self.with_style(st.quote, &t.children);
                self.pop_block();
                self.gap_after = true;
            }
            "share" => {
                self.gap_before();
                let bar = vec![Span::styled("│ ", st.quote)];
                self.push_block(bar.clone(), bar);
                let author = t.attr("author").unwrap_or("someone").to_owned();
                self.with_style(st.dim, &[Node::Text(format!("↻ shared from {author}"))]);
                if let Some(posted) = t.attr("posted").filter(|p| !p.is_empty()) {
                    self.with_style(st.dim, &[Node::Text(format!(" · {posted}"))]);
                }
                let n = t.attr("link").and_then(|l| self.link(l));
                self.marker(n);
                self.text("\n");
                self.with_style(st.quote, &t.children);
                self.pop_block();
                self.gap_after = true;
            }
            "code" | "pre" => self.code_block(&flatten(&t.children)),
            "nobb" | "noparse" => self.text(&flatten(&t.children)),
            "list" | "ul" | "ol" | "checklist" => self.list(t),
            "table" => self.table(t),
            "h" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.gap_before();
                self.with_style(st.heading, &t.children);
                self.block_break();
            }
            "hr" => {
                self.flush();
                let w = self.avail();
                self.emit(vec![Span::styled("─".repeat(w), st.dim)]);
                self.trim_next = true;
            }
            "br" => self.text("\n"),
            "spoiler" | "open" => {
                let default = if t.name == "spoiler" {
                    "Spoiler"
                } else {
                    "Details"
                };
                let title = if t.arg.is_empty() {
                    default
                } else {
                    t.arg.as_str()
                };
                if self.o.reveal {
                    self.gap_before();
                    self.with_style(st.dim, &[Node::Text(format!("▾ {title}"))]);
                    let bar = vec![Span::styled("┊ ", st.dim)];
                    self.push_block(bar.clone(), bar);
                    self.nodes(&t.children);
                    self.pop_block();
                    self.gap_after = true;
                } else {
                    self.hidden(&format!("▸ {title}"));
                }
            }
            "center" | "left" | "right" | "justify" | "p" | "div" => {
                self.block_break();
                self.nodes(&t.children);
                self.block_break();
            }
            "crypt" => self.with_style(st.dim, &[Node::Text("[encrypted content]".into())]),
            "attachment" => self.with_style(
                st.media,
                &[Node::Text(format!("{} attachment", st.icons.attach))],
            ),
            "map" => self.with_style(st.dim, &[Node::Text("[map]".into())]),
            // Viewer-conditional content: we are a logged-in viewer, not the page owner.
            "observer" if t.arg == "0" => {}
            "channel" if t.arg == "1" => {}
            // Placeholders that need hub/viewer data we don't render.
            "*" | "baseurl" | "sitename" => {}
            n if n.starts_with("observer.") => {}
            _ => self.nodes(&t.children),
        }
    }

    fn media(&mut self, kind: MediaKind, t: &Tag) {
        let (url, body_alt) = media_src(t);
        let arg_url = body_alt.is_some() || url == t.arg;
        let size = parse_size(&t.arg);
        let alt = t
            .attr("alt")
            .map(str::to_owned)
            .or(body_alt)
            .or_else(|| (!t.arg.is_empty() && size.is_none() && !arg_url).then(|| t.arg.clone()))
            .unwrap_or_else(|| file_name(&url));
        let (icon, label) = match kind {
            MediaKind::Image => (self.o.styles.icons.image, "image"),
            MediaKind::Video => (self.o.styles.icons.video, "video"),
            MediaKind::Audio => (self.o.styles.icons.audio, "audio"),
        };
        self.gap_before();
        let n = self.link(&url);
        let marker = n.map(|n| format!(" [{n}]")).unwrap_or_default();
        // One line: the caption is cut to fit rather than wrapped.
        let room = self
            .avail()
            .saturating_sub(icon.width() + 1 + marker.width());
        let caption = clip(&format!("{label} · {alt}"), room);
        let mut spans = vec![Span::styled(
            format!("{icon} {caption}"),
            self.o.styles.media,
        )];
        if !marker.is_empty() {
            spans.push(Span::styled(marker, self.o.styles.dim));
        }
        self.emit(spans);
        let line = self.out.lines.len() - 1;
        self.out.media.push(Media {
            kind,
            url,
            alt,
            line,
            size,
        });
        self.trim_next = true;
        self.gap_after = true;
    }

    fn code_block(&mut self, src: &str) {
        self.gap_before();
        let src = src.trim_matches('\n');
        let indent = vec![Span::styled("  ", self.o.styles.code)];
        self.blocks.push(Block {
            first: indent.clone(),
            rest: indent,
            used: false,
        });
        let avail = self.avail();
        for raw in src.split('\n') {
            let line = raw.trim_end_matches('\r').replace('\t', "    ");
            let mut cur = String::new();
            let mut w = 0;
            for c in line.chars() {
                let cw = c.width().unwrap_or(0);
                if w + cw > avail {
                    self.emit(vec![Span::styled(
                        std::mem::take(&mut cur),
                        self.o.styles.code,
                    )]);
                    w = 0;
                }
                cur.push(c);
                w += cw;
            }
            self.emit(vec![Span::styled(cur, self.o.styles.code)]);
        }
        self.blocks.pop();
        self.trim_next = true;
        self.gap_after = true;
    }

    fn list(&mut self, t: &Tag) {
        // Items are separated by `[*]` markers, or are `[li]` children.
        let mut items: Vec<Vec<Node>> = Vec::new();
        let mut cur: Vec<Node> = Vec::new();
        let mut started = false;
        for n in &t.children {
            match n {
                Node::Tag(m) if m.name == "*" => {
                    if started || !is_blank(&cur) {
                        items.push(std::mem::take(&mut cur));
                    }
                    cur.clear();
                    started = true;
                }
                Node::Tag(m) if m.name == "li" => {
                    if !is_blank(&cur) {
                        items.push(std::mem::take(&mut cur));
                    }
                    cur.clear();
                    items.push(m.children.clone());
                }
                n => cur.push(n.clone()),
            }
        }
        if !is_blank(&cur) {
            items.push(cur);
        }
        self.gap_before();
        let style = match (t.name.as_str(), t.arg.as_str()) {
            ("ol", _) | (_, "1") => ListStyle::Number,
            (_, "a") => ListStyle::Lower,
            (_, "A") => ListStyle::Upper,
            (_, "i") => ListStyle::Roman,
            (_, "I") => ListStyle::Roman,
            ("checklist", _) => ListStyle::Check,
            _ => ListStyle::Bullet,
        };
        for (i, item) in items.iter().enumerate() {
            let label = style.label(i);
            let pad = " ".repeat(label.width());
            self.push_block(
                vec![Span::styled(label, self.o.styles.dim)],
                vec![Span::raw(pad)],
            );
            self.nodes(item);
            self.pop_block();
        }
        self.gap_after = true;
    }

    fn table(&mut self, t: &Tag) {
        self.gap_before();
        for row in &t.children {
            let Node::Tag(tr) = row else { continue };
            if tr.name != "tr" {
                self.nodes(std::slice::from_ref(row));
                continue;
            }
            let mut first = true;
            for cell in &tr.children {
                let Node::Tag(c) = cell else { continue };
                if !first {
                    self.styles.push(self.o.styles.dim);
                    self.text(" │ ");
                    self.styles.pop();
                }
                first = false;
                let style = if c.name == "th" {
                    Style::new().add_modifier(Modifier::BOLD)
                } else {
                    Style::new()
                };
                // Cells are inline: drop their line breaks.
                let text = flatten(&c.children)
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                self.styles.push(style);
                self.text(&text);
                self.styles.pop();
            }
            self.flush();
        }
        self.trim_next = true;
        self.gap_after = true;
    }
}

enum ListStyle {
    Bullet,
    Number,
    Lower,
    Upper,
    Roman,
    Check,
}

impl ListStyle {
    fn label(&self, i: usize) -> String {
        match self {
            ListStyle::Bullet => "• ".into(),
            ListStyle::Check => "☐ ".into(),
            ListStyle::Number => format!("{}. ", i + 1),
            ListStyle::Lower => format!("{}. ", alpha(i)),
            ListStyle::Upper => format!("{}. ", alpha(i).to_ascii_uppercase()),
            ListStyle::Roman => format!("{}. ", roman(i + 1)),
        }
    }
}

fn alpha(i: usize) -> String {
    let mut s = String::new();
    let mut n = i + 1;
    while n > 0 {
        n -= 1;
        s.insert(0, (b'a' + (n % 26) as u8) as char);
        n /= 26;
    }
    s
}

fn roman(mut n: usize) -> String {
    const R: [(usize, &str); 13] = [
        (1000, "m"),
        (900, "cm"),
        (500, "d"),
        (400, "cd"),
        (100, "c"),
        (90, "xc"),
        (50, "l"),
        (40, "xl"),
        (10, "x"),
        (9, "ix"),
        (5, "v"),
        (4, "iv"),
        (1, "i"),
    ];
    let mut s = String::new();
    for (v, r) in R {
        while n >= v {
            s.push_str(r);
            n -= v;
        }
    }
    s
}

fn is_blank(nodes: &[Node]) -> bool {
    nodes
        .iter()
        .all(|n| matches!(n, Node::Text(t) if t.trim().is_empty()))
}

/// Text content of nodes, markup dropped.
fn flatten(nodes: &[Node]) -> String {
    let mut s = String::new();
    for n in nodes {
        match n {
            Node::Text(t) => s.push_str(&decode_entities(t)),
            Node::Tag(t) => s.push_str(&flatten(&t.children)),
        }
    }
    s
}

fn tokenize(s: &str, style: Style, out: &mut Vec<Tok>) {
    let mut word = String::new();
    for c in s.chars() {
        if c == '\n' || c == ' ' || c == '\t' || c == '\u{a0}' {
            if !word.is_empty() {
                out.push(Tok::Word(std::mem::take(&mut word), style));
            }
            out.push(if c == '\n' {
                Tok::Break
            } else {
                Tok::Space(style)
            });
        } else {
            word.push(c);
        }
    }
    if !word.is_empty() {
        out.push(Tok::Word(word, style));
    }
}

/// Joins neighbouring spans of the same style.
fn merge(spans: Vec<Span<'static>>) -> Vec<Span<'static>> {
    let mut out: Vec<Span<'static>> = Vec::with_capacity(spans.len());
    for s in spans {
        match out.last_mut() {
            Some(prev) if prev.style == s.style => prev.content.to_mut().push_str(&s.content),
            _ => out.push(s),
        }
    }
    out
}

fn parse_size(arg: &str) -> Option<(u32, u32)> {
    let (w, h) = arg.split_once(['x', 'X'])?;
    Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
}

/// A media tag's URL, and the caption when the URL is in the argument:
/// `[img=URL]alt[/img]`, or `[img]URL[/img]` / `[img=WxH]URL[/img]`.
fn media_src(t: &Tag) -> (String, Option<String>) {
    let text = flatten(&t.children).trim().to_owned();
    if t.arg.contains("://") || t.arg.starts_with('/') {
        (t.arg.clone(), Some(text).filter(|a| !a.is_empty()))
    } else {
        (text, None)
    }
}

/// `s` cut to `w` columns, ending in `…` when cut.
fn clip(s: &str, w: usize) -> String {
    if s.width() <= w {
        return s.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if used + cw + 1 > w {
            break;
        }
        used += cw;
        out.push(c);
    }
    out.truncate(out.trim_end().len());
    out.push('…');
    out
}

fn file_name(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    path.rsplit('/')
        .find(|s| !s.is_empty())
        .unwrap_or(url)
        .to_owned()
}

fn parse_color(s: &str) -> Option<Color> {
    let s = s.trim().to_ascii_lowercase();
    if let Some(hex) = s.strip_prefix('#') {
        let v = u32::from_str_radix(hex, 16).ok()?;
        return match hex.len() {
            6 => Some(Color::Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)),
            3 => Some(Color::Rgb(
                ((v >> 8) & 0xf) as u8 * 17,
                ((v >> 4) & 0xf) as u8 * 17,
                (v & 0xf) as u8 * 17,
            )),
            _ => None,
        };
    }
    Some(match s.as_str() {
        "red" => Color::Red,
        "green" => Color::Green,
        "blue" => Color::Blue,
        "yellow" => Color::Yellow,
        "cyan" | "aqua" => Color::Cyan,
        "magenta" | "fuchsia" => Color::Magenta,
        "white" => Color::White,
        "black" => Color::Black,
        "gray" | "grey" => Color::Gray,
        "orange" => Color::Rgb(255, 165, 0),
        "purple" => Color::Rgb(128, 0, 128),
        "pink" => Color::Rgb(255, 192, 203),
        "brown" => Color::Rgb(165, 42, 42),
        _ => return None,
    })
}

/// Media URLs in a BBCode body, in order, without rendering it (for prefetching).
pub fn media_urls(body: &str, mimetype: &str) -> Vec<(MediaKind, String)> {
    fn walk(nodes: &[Node], out: &mut Vec<(MediaKind, String)>) {
        for n in nodes {
            let Node::Tag(t) = n else { continue };
            let kind = match t.name.as_str() {
                "img" | "zmg" => Some(MediaKind::Image),
                "video" | "zvideo" => Some(MediaKind::Video),
                "audio" | "zaudio" => Some(MediaKind::Audio),
                _ => None,
            };
            match kind {
                Some(k) => out.push((k, media_src(t).0)),
                None => walk(&t.children, out),
            }
        }
    }
    let mut out = Vec::new();
    if matches!(mimetype, "" | "text/bbcode") {
        walk(&parse(body), &mut out);
    }
    out
}

/// Decodes the HTML entities that appear in stored bodies.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        // Byte search: `;` is ASCII, so the index is a char boundary even when
        // the 12-byte window ends inside a multi-byte char.
        let end = tail.bytes().take(12).position(|b| b == b';');
        let decoded = end.and_then(|e| {
            let ent = &tail[1..e];
            let c = match ent {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" | "#39" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => ent
                    .strip_prefix("#x")
                    .or_else(|| ent.strip_prefix("#X"))
                    .and_then(|h| u32::from_str_radix(h, 16).ok())
                    .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                    .and_then(char::from_u32),
            };
            c.map(|c| (c, e + 1))
        });
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &tail[len..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// Rough HTML → text for `text/html` bodies: block tags become line breaks.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let Some(e) = rest[i..].find('>') else {
            out.push_str(&rest[i..]);
            return decode_entities(&out);
        };
        let tag = rest[i + 1..i + e]
            .trim_start_matches('/')
            .to_ascii_lowercase();
        let name = tag.split([' ', '/']).next().unwrap_or("");
        let block = matches!(
            name,
            "p" | "div" | "li" | "h1" | "h2" | "h3" | "h4" | "tr" | "blockquote"
        );
        if name == "br" || (block && !out.is_empty() && !out.ends_with('\n')) {
            out.push('\n');
        }
        rest = &rest[i + e + 1..];
    }
    out.push_str(rest);
    decode_entities(&out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(body: &str, width: u16) -> Rendered {
        r_opts(body, width, false)
    }

    fn r_opts(body: &str, width: u16, reveal: bool) -> Rendered {
        let styles = Styles::default();
        render(
            body,
            "text/bbcode",
            &Options {
                width,
                reveal,
                styles: &styles,
                colors: true,
            },
        )
    }

    fn text(r: &Rendered) -> Vec<String> {
        r.lines.iter().map(|l| l.to_string()).collect()
    }

    #[test]
    fn wraps_words_and_keeps_breaks() {
        assert_eq!(
            text(&r("one two three four five six", 10)),
            ["one two", "three four", "five six"]
        );
        assert_eq!(text(&r("a\nb\n\nc", 10)), ["a", "b", "", "c"]);
        assert_eq!(
            text(&r("https://example.org/a/very/long/path", 10)).len(),
            4
        );
        assert!(
            text(&r("x ".repeat(50).as_str(), 20))
                .iter()
                .all(|l| l.width() <= 20)
        );
    }

    #[test]
    fn inline_styles_and_links() {
        let out = r(
            "a [b]bold[/b] [url=https://x.org]site[/url] [zrl=https://h/c/bob]bob[/zrl] [url]https://x.org[/url]",
            80,
        );
        assert_eq!(text(&out), ["a bold site[1] bob[2] https://x.org[1]"]);
        assert_eq!(out.links, ["https://x.org", "https://h/c/bob"]);
        let bold = &out.lines[0]
            .spans
            .iter()
            .find(|s| s.content == "bold")
            .unwrap()
            .style;
        assert!(bold.add_modifier.contains(Modifier::BOLD));
        // Non-openable schemes are styled but not numbered.
        let out = r("[url=javascript:alert(1)]x[/url]", 80);
        assert!(out.links.is_empty());
        assert_eq!(text(&out), ["x"]);
    }

    #[test]
    fn quotes_shares_and_code_blocks() {
        assert_eq!(
            text(&r(
                "before\n[quote=Ann]hello there friend[/quote]\nafter",
                14
            )),
            [
                "before",
                "",
                "│ Ann wrote:",
                "│ hello there",
                "│ friend",
                "",
                "after"
            ]
        );
        let out = r(
            "[share author='Bob' link='https://h/item/1' posted='2026-01-01']shared text[/share]",
            60,
        );
        assert_eq!(
            text(&out),
            ["│ ↻ shared from Bob · 2026-01-01[1]", "│ shared text"]
        );
        assert_eq!(
            text(&r("[code]\nfn main() {\n\tx [b]y[/b]\n}\n[/code]", 40)),
            ["  fn main() {", "      x [b]y[/b]", "  }"]
        );
        // Nested quotes stack their bars.
        assert_eq!(
            text(&r("[quote][quote]in[/quote]out[/quote]", 20)),
            ["│ │ in", "│", "│ out"]
        );
    }

    #[test]
    fn lists_with_hanging_indent() {
        assert_eq!(
            text(&r(
                "[list]\n[*] first item wraps here\n[*] second\n[/list]",
                14
            )),
            ["• first item", "  wraps here", "• second"]
        );
        assert_eq!(text(&r("[list=1][*]a[*]b[/list]", 20)), ["1. a", "2. b"]);
        assert_eq!(
            text(&r("[ol][li]x[/li][li]y[/li][/ol]", 20)),
            ["1. x", "2. y"]
        );
        assert_eq!(text(&r("[list=i][*]a[*]b[*]c[*]d[/list]", 20))[3], "iv. d");
        assert_eq!(alpha(27), "ab");
    }

    #[test]
    fn media_placeholders_and_hidden_content() {
        let out = r("look [zmg=640x480]https://h/photo/abc.jpg[/zmg] nice", 60);
        assert_eq!(
            text(&out),
            ["look", "", "▣ image · abc.jpg [1]", "", "nice"]
        );
        assert_eq!(out.media[0].line, 2);
        assert_eq!(out.media[0].size, Some((640, 480)));
        let out = r("[img alt=\"a cat\"]https://h/c.png[/img]", 60);
        assert_eq!(out.media[0].alt, "a cat");

        let out = r("[spoiler=Ending]he dies[/spoiler]", 60);
        assert!(out.has_hidden);
        assert_eq!(text(&out), ["▸ Ending (v to show)"]);
        assert_eq!(
            text(&r_opts("[spoiler=Ending]he dies[/spoiler]", 60, true)),
            ["▾ Ending", "┊ he dies"]
        );

        let body = "[summary]Short version[/summary]\nThe long version.";
        assert_eq!(
            text(&r(body, 60)),
            ["Short version", "", "▸ read more (v to show)"]
        );
        assert_eq!(
            text(&r_opts(body, 60, true)),
            ["Short version", "The long version."]
        );
    }

    #[test]
    fn degrades_gracefully() {
        assert_eq!(
            text(&r(
                "[font=serif][size=20]big[/size][/font] [unknowntag]x[/unknowntag]",
                60
            )),
            ["big x"]
        );
        assert_eq!(text(&r("[b]never closed", 60)), ["never closed"]);
        assert_eq!(text(&r("a [/b] b", 60)), ["a [/b] b"]);
        assert_eq!(
            text(&r(
                "[observer=0]hidden[/observer][observer=1]shown[/observer]",
                60
            )),
            ["shown"]
        );
        assert_eq!(
            text(&r("caf&eacute; &amp; &#128512; &lt;b&gt;", 60)),
            ["caf&eacute; & 😀 <b>"]
        );
        assert_eq!(
            text(&r(
                "[table][tr][th]A[/th][th]B[/th][/tr][tr][td]1[/td][td]2[/td][/tr][/table]",
                60
            )),
            ["A │ B", "1 │ 2"]
        );
        assert_eq!(
            text(&r("[hr]", 5)),
            ["─────".chars().chain("───".chars()).collect::<String>()]
        );
        assert!(text(&r("", 60)).is_empty());
    }

    #[test]
    fn media_urls_take_the_url_from_the_argument() {
        assert_eq!(
            media_urls("[img=https://h/p.jpg?a=1&amp;b=2]A caption[/img]", ""),
            [(MediaKind::Image, "https://h/p.jpg?a=1&b=2".to_owned())]
        );
    }

    #[test]
    fn media_urls_without_rendering() {
        let urls = media_urls(
            "a [quote][zmg=1x2]https://h/p.jpg[/zmg][/quote] [video]https://h/v.mp4[/video] [code][img]x[/img][/code]",
            "",
        );
        assert_eq!(
            urls,
            [
                (MediaKind::Image, "https://h/p.jpg".to_owned()),
                (MediaKind::Video, "https://h/v.mp4".to_owned())
            ]
        );
        assert!(media_urls("[img]x[/img]", "text/html").is_empty());
    }

    #[test]
    fn other_mimetypes() {
        let styles = Styles::default();
        let o = Options {
            width: 60,
            reveal: false,
            styles: &styles,
            colors: false,
        };
        let html = render("<p>Hello <b>you</b></p><p>a &amp; b</p>", "text/html", &o);
        assert_eq!(text(&html), ["Hello you", "a & b"]);
        let plain = render("[b]not bbcode[/b]", "text/plain", &o);
        assert_eq!(text(&plain), ["[b]not bbcode[/b]"]);
    }

    #[test]
    fn source_links_and_img_with_url_arg() {
        let out = r(
            "#^[url=https://a.example/x]Title[/url]\n[img=https://i.example/p.jpg?w=1&amp;q=2]A long caption that will not fit here[/img]",
            30,
        );
        assert_eq!(text(&out)[0], "Title[1]");
        assert_eq!(text(&out)[2], "▣ image · A long caption… [2]");
        assert_eq!(out.media[0].url, "https://i.example/p.jpg?w=1&q=2");
    }

    #[test]
    fn renders_real_fixture_bodies() {
        let p = format!(
            "{}/../../fixtures/api/network-page.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
        for item in v["data"].as_array().unwrap() {
            let out = r(item["body"].as_str().unwrap(), 40);
            assert!(!out.lines.is_empty());
            assert!(out.lines.iter().all(|l| l.width() <= 40));
        }
    }

    #[test]
    fn multibyte_text_never_splits_a_char() {
        // A link whose target is prose with an umlaut at byte 6 (a real post).
        let link = "[url=UBA-Präsident Dirk Messner: „Durch]x[/url]";
        assert_eq!(text(&r(link, 40)), ["x"]);
        // `&` followed by multi-byte text across the entity window.
        for body in ["&ääääääääää", "a &aaaaaaaaaaä; b", "&#228;&auml"] {
            r(body, 40);
        }
        assert_eq!(text(&r("&#228;b", 40)), ["äb"]);
    }
}
