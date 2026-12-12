/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: Apache-2.0 OR MIT
 */

//! Zero-access fork: the HTML-to-text conversion of mail-parser 1.0.1
//! (`decoders/html/text.rs`, complete mode only), which fork 0.4.0's vacation
//! writer used to derive the text part of an HTML-only response. mail-parser
//! 1.0.4 changed the conversion (block elements, table cells, attribute
//! values), so the legacy source check carries the released rules here. The
//! entity table and decoder did not change between the two versions, so
//! entities are decoded through the current crate's public token helper.

const COMMENT_OPEN: &[u8] = b"--";
const COMMENT_CLOSE: &[u8] = b"--";
const COMMENT_BANG_CLOSE: &[u8] = b"--!";
const NAMED_TAG: usize = 1;

static TEXT_DELIMITERS: [bool; 256] = delimiters(b"<&; \t\r\n");
static TAG_DELIMITERS: [bool; 256] = delimiters(b"<>/ \t\r\n");

const fn delimiters(bytes: &[u8]) -> [bool; 256] {
    let mut table = [false; 256];
    let mut index = 0;
    while index < bytes.len() {
        table[bytes[index] as usize] = true;
        index += 1;
    }
    table
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tag {
    Break,
    Paragraph,
    Head,
    Style,
    Script,
    Template,
}

impl Tag {
    fn parse(name: &[u8]) -> Option<Tag> {
        [
            (&b"br"[..], Tag::Break),
            (b"p", Tag::Paragraph),
            (b"head", Tag::Head),
            (b"style", Tag::Style),
            (b"script", Tag::Script),
            (b"template", Tag::Template),
        ]
        .into_iter()
        .find_map(|(tag, kind)| name.eq_ignore_ascii_case(tag).then_some(kind))
    }
}

pub(super) fn legacy_html_to_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    convert(input, &mut out);
    out
}

fn convert(input: &str, out: &mut String) {
    let bytes = input.as_bytes();
    let mut sink = Sink {
        input,
        bytes,
        out,
        pending_start: 0,
        pending_end: 0,
    };
    let mut in_tag = false;
    let mut in_head = false;
    let mut in_style = false;
    let mut in_script = false;
    let mut in_template = false;
    let mut is_token_start = true;
    let mut is_after_space = false;
    let mut is_tag_close = false;
    let mut is_new_line = true;
    let mut token_start = 0;
    let mut token_end = 0;
    let mut tag_token_pos = 0;
    let mut pos = 0;

    loop {
        let hidden = in_head || in_style || in_script || in_template;
        if in_tag {
            if tag_token_pos > NAMED_TAG {
                pos = find(bytes, pos, |byte| byte == b'<' || byte == b'>');
            } else if !is_token_start {
                let run = run_until(bytes, pos, &TAG_DELIMITERS);
                if run > 0 {
                    pos += run;
                    token_end = pos - 1;
                }
            }
        } else if hidden {
            pos = find(bytes, pos, |byte| byte == b'<');
        } else {
            let run = run_until(bytes, pos, &TEXT_DELIMITERS);
            if run > 0 {
                if is_token_start {
                    token_start = pos;
                    is_token_start = false;
                }
                pos += run;
                token_end = pos - 1;
            }
        }
        let Some(&ch) = bytes.get(pos) else {
            break;
        };
        match ch {
            b'<' => {
                if !in_tag && !hidden && !is_token_start {
                    sink.emit(token_start, token_end + 1, is_after_space);
                    is_after_space = false;
                }
                tag_token_pos = 0;
                in_tag = true;
                is_token_start = true;
                is_tag_close = false;
                pos += 1;
                continue;
            }
            b'>' if in_tag => {
                if tag_token_pos >= NAMED_TAG
                    && let Some(tag) = bytes.get(token_start..token_end + 1)
                {
                    match Tag::parse(tag) {
                        Some(found @ (Tag::Break | Tag::Paragraph))
                            if found == Tag::Break || is_tag_close =>
                        {
                            sink.newline();
                            is_after_space = false;
                            is_new_line = true;
                        }
                        Some(Tag::Head) => in_head = !is_tag_close,
                        Some(Tag::Style) => in_style = !is_tag_close,
                        Some(Tag::Script) => in_script = !is_tag_close,
                        Some(Tag::Template) => in_template = !is_tag_close,
                        Some(Tag::Break | Tag::Paragraph) | None => {}
                    }
                }
                in_tag = false;
                is_token_start = true;
                pos += 1;
                continue;
            }
            b'/' if in_tag => {
                if tag_token_pos == 0 {
                    is_tag_close = true;
                }
                pos += 1;
                continue;
            }
            b'!' if in_tag
                && tag_token_pos == 0
                && bytes.get(pos + 1..pos + 1 + COMMENT_OPEN.len()) == Some(COMMENT_OPEN) =>
            {
                let Some(close) = comment_close(bytes, pos + 1) else {
                    break;
                };
                in_tag = false;
                is_token_start = true;
                pos = close + 1;
                continue;
            }
            b' ' | b'\t' | b'\r' | b'\n' => {
                if !in_tag && !hidden {
                    if !is_token_start {
                        sink.emit(token_start, token_end + 1, is_after_space && !is_new_line);
                        is_new_line = false;
                    }
                    is_after_space = true;
                }
                is_token_start = true;
                pos += 1;
                continue;
            }
            b'&' if !in_tag && !is_token_start && !in_head => {
                if in_style || in_script || in_template {
                    pos += 1;
                    continue;
                }
                sink.emit(token_start, token_end + 1, is_after_space && !is_new_line);
                is_new_line = false;
                is_token_start = true;
                is_after_space = false;
            }
            b';' if !in_tag && !is_token_start && !in_head => {
                if in_style || in_script || in_template {
                    pos += 1;
                    continue;
                }
                sink.emit(token_start, pos + 1, is_after_space && !is_new_line);
                is_token_start = true;
                is_after_space = false;
                is_new_line = false;
                pos += 1;
                continue;
            }
            _ => (),
        }
        if is_token_start {
            is_token_start = false;
            if in_tag {
                tag_token_pos += 1;
                if tag_token_pos > NAMED_TAG {
                    pos += 1;
                    continue;
                }
            }
            token_start = pos;
        }
        token_end = pos;
        pos += 1;
    }

    if !in_tag && !is_token_start && !(in_head || in_style || in_script || in_template) {
        sink.emit(token_start, token_end + 1, is_after_space && !is_new_line);
    }
    sink.flush();
}

fn find(bytes: &[u8], pos: usize, search: impl Fn(u8) -> bool) -> usize {
    bytes
        .get(pos..)
        .and_then(|rest| rest.iter().position(|&byte| search(byte)))
        .map_or(bytes.len(), |offset| pos + offset)
}

fn run_until(bytes: &[u8], pos: usize, delimiters: &[bool; 256]) -> usize {
    let rest = bytes.get(pos..).unwrap_or_default();
    rest.iter()
        .position(|&byte| delimiters[usize::from(byte)])
        .unwrap_or(rest.len())
}

fn comment_close(bytes: &[u8], comment_start: usize) -> Option<usize> {
    let mut pos = comment_start;
    loop {
        let close = pos + bytes.get(pos..)?.iter().position(|&byte| byte == b'>')?;
        let comment = bytes.get(comment_start..close)?;
        if comment.ends_with(COMMENT_CLOSE)
            || comment
                .strip_prefix(COMMENT_OPEN)
                .is_some_and(|body| body.ends_with(COMMENT_BANG_CLOSE))
        {
            return Some(close);
        }
        pos = close + 1;
    }
}

/// The entity decoder of mail-parser 1.0.1, unchanged in 1.0.4, reached
/// through the public token helper: it appends the decoded character, or the
/// token itself when the token is not an entity.
fn decode_entity(token: &str) -> Option<char> {
    let mut decoded = String::new();
    mail_parser::decoders::html::add_html_token(&mut decoded, token.as_bytes(), false);
    if decoded == token {
        None
    } else {
        decoded.chars().next()
    }
}

struct Sink<'x, 'o> {
    input: &'x str,
    bytes: &'x [u8],
    out: &'o mut String,
    pending_start: usize,
    pending_end: usize,
}

impl Sink<'_, '_> {
    fn emit(&mut self, start: usize, end: usize, add_space: bool) {
        let Some(token) = self.input.get(start..end) else {
            return;
        };
        if let Some(ch) = decode_entity(token) {
            self.flush();
            if add_space {
                self.out.push(' ');
            }
            self.out.push(ch);
            return;
        }
        let span_start = match start.checked_sub(1) {
            Some(space) if add_space && self.bytes.get(space) == Some(&b' ') => space,
            _ if add_space => {
                self.flush();
                self.out.push(' ');
                start
            }
            _ => start,
        };
        if self.pending_start < self.pending_end && self.pending_end == span_start {
            self.pending_end = end;
        } else {
            self.flush();
            self.pending_start = span_start;
            self.pending_end = end;
        }
    }

    fn newline(&mut self) {
        self.flush();
        self.out.push('\n');
    }

    fn flush(&mut self) {
        if let Some(pending) = self.input.get(self.pending_start..self.pending_end) {
            self.out.push_str(pending);
        }
        self.pending_start = self.pending_end;
    }
}

#[cfg(test)]
mod tests {
    use super::legacy_html_to_text;

    /// mail-parser 1.0.1's conversion, which differs from 1.0.4's for block
    /// elements and attribute values.
    #[test]
    fn legacy_html_to_text_keeps_the_released_rules() {
        for (html, text) in [
            ("<p>a</p><p>b</p>", "a\nb\n"),
            ("<div>a</div><div>b</div>", "ab"),
            ("a&amp;b &lt;c&gt;", "a&b <c>"),
            ("<b>bold</b> text<br>next", "bold text\nnext"),
            ("<head><title>t</title></head>body", "body"),
        ] {
            assert_eq!(legacy_html_to_text(html), text, "{html:?}");
        }
        assert_ne!(
            legacy_html_to_text("<div>a</div><div>b</div>"),
            mail_parser::decoders::html::html_to_text("<div>a</div><div>b</div>"),
            "the current crate's rule differs"
        );
    }
}
