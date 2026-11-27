# TUI design guidelines

How a terminal view should look. The direction follows the web's brief
(`hubzilla-spa/src/docs/dev/en/2-interface/design-guidelines.md`): **elegant and
calm** — content first, quiet chrome, space instead of boxes, one clear action
per view, and never fighting the user's theme. A terminal has one font size and
a fixed cell grid, so hierarchy comes from weight, tone, position and space.

The reference implementation is `crates/solidified-tui/src/tui/post.rs` (posts,
comments, cards, list rows), the thread window in `tui/draw.rs`, and for every
other list `draw::grid_list` (rows of `GridRow`: gutter, optional avatar,
selection background, optional spacing). Build new lists with it rather than
with a bare `List` and a highlight style.

## Principles

1. **Space before boxes.** A border goes around a *region* (nav, main column,
   a widget, a window), never around an item inside it. Items are separated by
   one blank line; sections by a quiet rule (`── 3 comments ──`).
2. **Content leads, chrome follows.** The author's name and the text carry the
   item; time, counts and state sit after it in the muted tone. Nothing in the
   chrome is brighter than the content.
3. **One accent per item.** The accent colour marks the single most important
   state of an item (selected, new, your like). Two accented things on one line
   means one of them should be muted.
4. **The theme's colours, always.** Colours come only from `Theme` fields
   (`base`, `muted`, `accent`, `raised`, `rule`, `selected`, `warning`,
   `danger`, `body.*`, `frame`). Never a literal colour.
5. **Every state survives without colour.** With the `terminal` theme or
   `NO_COLOR`, each state is still readable through a glyph, a word or a
   modifier (bold, dim, reversed). Colour only reinforces.
6. **Quiet by default.** Zero counts, "public", "not edited" and similar
   defaults are not shown. Show what is different, not what is normal.

## The grid

Every item list (feed cards, list rows, thread entries, widget rows) uses the
same columns, so the eye finds the same things in the same place:

```
col 0  1  2 …5  6  7  8 …
    ▌  ·  AVAT  ·  ·  🔒 Name                     ★  ✎  3h
    ▌  ·  AVAT  ·  ·  name@hub.example
    ▌  ·  ·  ·  ·  ·  Title, then text wrapped at the measure
    ▌  ·  ·  ·  ·  ·  ──────────────────────────────────
    ▌  ·  ·  ·  ·  ·  👍 2   👎   ↻   💬 5
```

- **Selection gutter** (cols 0–1): `▌` in the accent on every line of the
  selected item, blank otherwise. Never a reversed block over a whole item.
- **Avatar** (4 × 2 cells, about square): on the item's first two lines, for
  rows that are people (posts, comments, notifications, connections, chat
  messages). Rows that aren't people (rooms, notes, events, outbox entries,
  folders) have no avatar column: their content starts right after the gutter.
- **Content column** starts two cells after the avatar. Name, title, body and
  the action line all start here; nothing hangs left of it.
- **Measure:** body text wraps at **76 columns** at most, however wide the
  panel. Windows are at most **100 columns** wide, centred. Long lines are the
  first thing that makes a terminal UI tiring to read.
- **Nesting** (thread replies) indents by **3 cells per level**, with a thread
  guide `│` in the `rule` tone under the parent's avatar. Depth is capped at
  **4** levels; deeper replies stay at level 4 and say whom they answer
  (`↳ Name`).

## Type and tone

The terminal has no sizes, so roles map to weight and tone:

| Role | Style |
|---|---|
| Author name | `base` + **bold** |
| Post title | `body.heading` (accent, bold) |
| Body text | `body.text` (the renderer's styles) |
| Meta: time, counts, privacy | `muted` |
| Separators ` · `, rules, thread guides | `rule` |
| One state per item (new, liked, pinned) | `accent` |
| Queued / failed | `warning` italic "queued" / `danger` "FAILED" |
| Selected item | `▌` accent gutter + `raised` background on its lines |

Avoid: all-caps labels (the nav group titles are the one exception), long
`A · B · C · D` meta strings (three parts at most), underlines other than links,
and blinking or reversed text for anything but the terminal theme's selection.

## Header and action bar (posts and comments)

Mirrors the web's `PostCard` (`hubzilla-spa/src/shared/stream/components/PostCard.tsx`):

- **Line 1:** `🔒` for restricted, then the name (bold) on the left; on the
  right, at the measure: badges (`✉ direct`, `📌`, `★`, `● new`, `queued`,
  `FAILED`), `✎` when edited, then **when**.
- **Line 2:** the author's address (muted), plus `↳ Name` / `↳ comment` context.
- **When** is relative and short: `now`, `5m`, `3h`, `2d`, then `24 Nov`, and
  `24 Nov 2025` for other years (`post::when`). Lists sorted by activity show
  the last activity; everything else shows when it was written.
- **Action bar**, under the text: `👍 likes`, `👎 dislikes` (only while the
  channel's `dislike` feature is on), `↻ repeats` (not on private posts),
  `💬 replies`. On a thread top it sits under a rule and every reaction shows,
  a bare icon at zero, like the web's buttons; on a comment only non-zero
  counts show. Your own reaction adds `(you)` in the accent. Keys (feed and post
  window, also in the ⋯ menu): `l` like, `d` dislike, `b` repeat (only on public posts). Link counts are
  not shown here (they read as repeats); `L` lists links.

## Avatars

- A person's picture when the daemon has cached it (`media/`), drawn with the
  terminal's image protocol (`ratatui-image`; halfblocks as the fallback).
- Otherwise **initials** on a theme frame colour (`theme.frame`, picked by
  the name so a person keeps their colour; reversed in the terminal theme).
  Never a blank square, never a broken-image marker.
- One shape everywhere: 4 × 2 cells. Widgets use the same size; in a widget
  (narrow) the avatar column appears only once the picture is cached, so a
  list of names stays compact.
- Only fully visible avatars are drawn; a half-scrolled item shows its initials
  column empty rather than a clipped picture.

## Threads (the post window)

```
  AV  🔒 Ann                              2d
  AV  ann@hub.example
      Title of the post
      Body at the measure, wrapping …
      ──────────────────────────────────────
      👍 3 (you)   ↻   💬 3

  ─────────────── 3 comments ───────────────

  AV  Bob                                2d
  AV  bob@hub.example
      First reply
   │
   │  AV  Ann                          1d
   │  AV  ann@hub.example
   │      Reply to Bob
   │
  AV  Cy                                 5h
  AV  cy@hub.example
      Another first-level reply
      👍 1
```

- The top post is the **hero**: full text, its action line, then the rule.
- First-level replies start at the hero's column (no indent); replies to them
  indent one level with a guide.
- One blank line between entries; the guide continues through it while the
  next entry is still inside that branch.
- Oldest first among siblings, depth-first (`thread_entries`).
- Selected entry: gutter bar + `raised` background; its links are the ones `L`
  and `1`–`9` open.

## Feed

- **Cards** (default): the item layout above, body cut to 8 lines with
  `… more` in muted, one blank line between cards, no rules.
- **List** (`V`): two-line rows — avatar, `Name · when`, then the first line of
  text — and the preview on the right with the same header as a card.
- The panel title says what the list is and how it is sorted
  (`Network · latest activity`); the hint bar says what keys do.

## Chat

- A run of one author's messages within 10 minutes shares one header
  (avatar, `Name · when`); a new author or a pause starts a new group after a
  blank line. Your own name is in the accent.
- Messages still in the outbox show as `You  sending…` (muted, italic) or
  `FAILED: reason (o)`.
- The input sits under a rule, behind a `›` prompt.

## Windows, popups, widgets

- Modal windows: centred, at most 100 × 90 % of the body, over a dimmed page
  (popups dim it too). Docked windows 72 columns wide. A window's title says what it holds (`Post · 3 comments`).
- Popups (⋯ menu, links, confirmations) are small, titled, and list their key
  letter first. Their selection is the same `▌` + `raised` as everywhere. A destructive choice asks first and its safe answer is the
  default selection.
- Messages after an action ("Approving Amy.", "Draft saved.", errors that
  aren't outbox failures) are toasts (the web's `ToastContainer`): set
  `App::notice`; it shows bottom right over everything (≤ 48 columns, 4
  lines, `raised` with an accent `▌` bar) for 4 s, longer for long text, then
  clears itself. One at a time, the newest wins. Never put lasting state in a
  toast: that belongs on the status line, an empty state, or the banner.
- Widgets are regions: border + title, rows on the same grid (avatar optional).
  A widget the terminal can't draw is a one-line `· web only` stub.

## Page headers

- A page with top-level halves (Connections: All / Pending / Forums;
  Directory: Everyone / Suggested / a search) shows them as a switcher on the
  first row inside its border, then a blank line (`draw::switcher`, the web's
  segmented `<Tabs>` in the header widget). The border title names the page
  only. The selected half is accent + bold + reversed, so it reads with
  `NO_COLOR`; a count follows a label when non-zero (`Pending 2`); a muted
  note may sit at the right. ←/→ switch (the old letter key stays as an alias).
- Only real halves get a switcher. Web switchers for views the terminal
  lacks (board/kanban, map, week/day) are not mirrored as dead segments.

## Empty, loading, offline

- Empty states sit on the grid (after the gutter), in the muted tone.
- Say what is missing and the one key that fixes it: *"No cached posts. Press s
  to sync, or c to write one."*
- Not fetched yet: *"Not fetched yet (the daemon fetches it while it's shown)."*
- No spinners. The status line carries online / offline / syncing.
- Offline or without a daemon, a one-line banner spans the top of the screen
  (the web's `Layout.tsx` offline banner): warning colour, bold, reversed, the
  text centred, saying what still works (cached content, queued writes) and,
  for a missing daemon, how to start it. It goes away by itself once online.

## Glyphs

| Glyph | Meaning |
|---|---|
| `▌` | selected item (gutter) / current nav entry |
| `│` | thread guide |
| `─` | section rule |
| `·` | separator |
| `🔒` | restricted audience |
| `✉` | direct message |
| `📌` | pinned |
| `★` | starred |
| `●` | new / unread |
| `👍` `👎` `↻` `💬` | likes, dislikes, repeats, comments (`♥` on articles/cards) |
| `↳` | reply to someone not shown directly above |
| `↗` | opens in the browser |
| `…` | text continues |

Use only these in item chrome; a new meaning gets a row here first.

## Checklist for a new view

1. Does every item sit on the grid (gutter, avatar, content column)?
2. Is body text capped at the measure?
3. Are items separated by space, with no box per item?
4. Is there at most one accented thing per item?
5. Are zero counts and default states left out?
6. Does it read with `NO_COLOR` (glyphs and words, not colour alone)?
7. Is the empty state a sentence with the key that fixes it?
8. Does the hint bar list the view's keys?
