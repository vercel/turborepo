use jsonc_parser::{Scanner, tokens::Token};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TextEdit {
    pub offset: usize,
    pub length: usize,
    pub content: String,
}

#[derive(Debug, Clone)]
pub(crate) struct FormattingOptions {
    pub insert_spaces: bool,
    pub tab_size: usize,
    pub eol: String,
}

impl FormattingOptions {
    pub(crate) fn from_text(text: &str) -> Self {
        let eol = if text.contains("\r\n") { "\r\n" } else { "\n" }.to_owned();
        let indent = first_indent(text);
        match indent {
            Some(indent) if indent.starts_with('\t') => Self {
                insert_spaces: false,
                tab_size: 1,
                eol,
            },
            Some(indent) => Self {
                insert_spaces: true,
                tab_size: indent.len().max(1),
                eol,
            },
            None => Self {
                insert_spaces: true,
                tab_size: 2,
                eol,
            },
        }
    }
}

pub(crate) fn apply_edit(text: &str, edit: &TextEdit) -> String {
    let mut output = String::with_capacity(text.len() - edit.length + edit.content.len());
    output.push_str(&text[..edit.offset]);
    output.push_str(&edit.content);
    output.push_str(&text[edit.offset + edit.length..]);
    output
}

pub(crate) fn apply_edits(text: &str, edits: &[TextEdit]) -> String {
    let mut output = text.to_owned();
    for edit in edits.iter().rev() {
        output = apply_edit(&output, edit);
    }
    output
}

pub(crate) fn with_formatting(
    text: &str,
    edit: &TextEdit,
    options: &FormattingOptions,
) -> Vec<TextEdit> {
    let mut new_text = apply_edit(text, edit);
    let mut begin = edit.offset as isize;
    let mut end = (edit.offset + edit.content.len()) as isize;

    if edit.length == 0 || edit.content.is_empty() {
        let bytes = new_text.as_bytes();
        while begin > 0 && !is_eol_byte(bytes[begin as usize - 1]) {
            begin -= 1;
        }
        while (end as usize) < new_text.len() && !is_eol_byte(bytes[end as usize]) {
            end += 1;
        }
    }

    let formatting_edits = format(
        &new_text,
        Some((begin as usize, (end - begin) as usize)),
        options,
        false,
        false,
    );

    for formatting_edit in formatting_edits.iter().rev() {
        new_text = apply_edit(&new_text, formatting_edit);
        begin = begin.min(formatting_edit.offset as isize);
        end = end.max((formatting_edit.offset + formatting_edit.length) as isize);
        end += formatting_edit.content.len() as isize - formatting_edit.length as isize;
    }

    let edit_length = text.len() as isize - (new_text.len() as isize - end) - begin;
    let content = new_text[begin as usize..end as usize].to_owned();
    vec![TextEdit {
        offset: begin as usize,
        length: edit_length as usize,
        content,
    }]
}

fn first_indent(text: &str) -> Option<&str> {
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let indent_len = line
            .bytes()
            .take_while(|byte| *byte == b' ' || *byte == b'\t')
            .count();
        if indent_len == 0 || indent_len == line.len() {
            continue;
        }
        if line.as_bytes()[indent_len].is_ascii_whitespace() {
            continue;
        }
        return Some(&line[..indent_len]);
    }
    None
}

fn is_eol_byte(byte: u8) -> bool {
    byte == b'\r' || byte == b'\n'
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormatToken {
    OpenBrace,
    CloseBrace,
    OpenBracket,
    CloseBracket,
    Comma,
    Colon,
    String,
    Number,
    True,
    False,
    Null,
    LineComment,
    BlockComment,
    Unknown,
    Eof,
}

#[derive(Debug, Clone, Copy)]
struct ScannedToken {
    kind: FormatToken,
    start: usize,
    end: usize,
    line_breaks: usize,
    has_error: bool,
}

struct FormatScanner<'a> {
    scanner: Scanner<'a>,
    text: &'a str,
    last_end: usize,
    failed: bool,
}

impl<'a> FormatScanner<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            scanner: Scanner::new(text),
            text,
            last_end: 0,
            failed: false,
        }
    }

    fn next_token(&mut self, keep_lines: bool) -> ScannedToken {
        if self.failed {
            return self.eof(keep_lines);
        }
        match self.scanner.scan() {
            Ok(Some(token)) => {
                let start = self.scanner.token_start();
                let end = self.scanner.token_end();
                let line_breaks = count_line_breaks(self.text, self.last_end, start, keep_lines);
                self.last_end = end;
                ScannedToken {
                    kind: match token {
                        Token::OpenBrace => FormatToken::OpenBrace,
                        Token::CloseBrace => FormatToken::CloseBrace,
                        Token::OpenBracket => FormatToken::OpenBracket,
                        Token::CloseBracket => FormatToken::CloseBracket,
                        Token::Comma => FormatToken::Comma,
                        Token::Colon => FormatToken::Colon,
                        Token::String(_) => FormatToken::String,
                        Token::Number(_) => FormatToken::Number,
                        Token::Boolean(true) => FormatToken::True,
                        Token::Boolean(false) => FormatToken::False,
                        Token::Null => FormatToken::Null,
                        Token::CommentLine(_) => FormatToken::LineComment,
                        Token::CommentBlock(_) => FormatToken::BlockComment,
                        Token::Word(_) => FormatToken::Unknown,
                    },
                    start,
                    end,
                    line_breaks,
                    has_error: false,
                }
            }
            Ok(None) => self.eof(keep_lines),
            Err(_) => {
                // The slice can end inside a multiline block comment. Report
                // the comment as a token with an error, as the TypeScript
                // scanner does, so formatting skips the truncated comment
                // instead of deleting its opener.
                let start = self.scanner.token_start();
                let end = self.text.len();
                let line_breaks = count_line_breaks(self.text, self.last_end, start, keep_lines);
                self.last_end = end;
                self.failed = true;
                let kind = if self
                    .text
                    .get(start..)
                    .is_some_and(|rest| rest.starts_with("/*"))
                {
                    FormatToken::BlockComment
                } else {
                    FormatToken::Unknown
                };
                ScannedToken {
                    kind,
                    start,
                    end,
                    line_breaks,
                    has_error: true,
                }
            }
        }
    }

    fn eof(&mut self, keep_lines: bool) -> ScannedToken {
        let end = self.text.len();
        let line_breaks = count_line_breaks(self.text, self.last_end, end, keep_lines);
        self.last_end = end;
        ScannedToken {
            kind: FormatToken::Eof,
            start: end,
            end,
            line_breaks,
            has_error: false,
        }
    }
}

fn count_line_breaks(text: &str, start: usize, end: usize, keep_lines: bool) -> usize {
    if start >= end {
        return 0;
    }
    let bytes = text.as_bytes();
    let mut count = 0;
    let mut index = start;
    while index < end {
        match bytes[index] {
            b'\r' => {
                count += 1;
                index += if index + 1 < end && bytes[index + 1] == b'\n' {
                    2
                } else {
                    1
                };
            }
            b'\n' => {
                count += 1;
                index += 1;
            }
            _ => index += 1,
        }
    }
    if keep_lines {
        count
    } else {
        usize::from(count > 0)
    }
}

fn format(
    document_text: &str,
    range: Option<(usize, usize)>,
    options: &FormattingOptions,
    keep_lines: bool,
    insert_final_newline: bool,
) -> Vec<TextEdit> {
    let (format_text_start, format_text, initial_indent_level, range_bounds) = match range {
        Some((offset, length)) => {
            let range_start = offset;
            let range_end = offset + length;
            let mut format_text_start = range_start;
            let bytes = document_text.as_bytes();
            while format_text_start > 0 && !is_eol_byte(bytes[format_text_start - 1]) {
                format_text_start -= 1;
            }
            let mut end_offset = range_end;
            while end_offset < document_text.len() && !is_eol_byte(bytes[end_offset]) {
                end_offset += 1;
            }
            let format_text = &document_text[format_text_start..end_offset];
            (
                format_text_start,
                format_text,
                compute_indent_level(format_text, options),
                Some((range_start, range_end)),
            )
        }
        None => (0, document_text, 0, Some((0, document_text.len()))),
    };

    let eol = get_eol(options, document_text);
    let tab_size = if options.tab_size == 0 {
        4
    } else {
        options.tab_size
    };
    let indent_value = if options.insert_spaces {
        " ".repeat(tab_size)
    } else {
        "\t".to_owned()
    };

    let mut scanner = FormatScanner::new(format_text);
    let mut edit_operations: Vec<TextEdit> = Vec::new();
    let mut indent_level: i32 = 0;

    let mut first = scanner.next_token(keep_lines);
    let mut number_line_breaks = first.line_breaks;
    let mut has_error = first.has_error;

    if keep_lines && number_line_breaks > 0 {
        add_edit(
            &mut edit_operations,
            document_text,
            0,
            0,
            &eol.repeat(number_line_breaks),
            range_bounds,
            has_error,
        );
    }

    if first.kind != FormatToken::Eof {
        let first_token_start = first.start + format_text_start;
        let initial_indent = indent_value.repeat(initial_indent_level as usize);
        add_edit(
            &mut edit_operations,
            document_text,
            format_text_start,
            first_token_start,
            &initial_indent,
            range_bounds,
            has_error,
        );
    }

    while first.kind != FormatToken::Eof {
        let first_token = first.kind;
        let mut first_token_end = first.end + format_text_start;
        let mut second = scanner.next_token(keep_lines);
        number_line_breaks = second.line_breaks;
        has_error = second.has_error;
        let mut replace_content = String::new();
        let mut needs_line_break = false;

        while number_line_breaks == 0
            && (second.kind == FormatToken::LineComment || second.kind == FormatToken::BlockComment)
        {
            let comment_token_start = second.start + format_text_start;
            add_edit(
                &mut edit_operations,
                document_text,
                first_token_end,
                comment_token_start,
                " ",
                range_bounds,
                has_error,
            );
            first_token_end = second.end + format_text_start;
            needs_line_break = second.kind == FormatToken::LineComment;
            replace_content = if needs_line_break {
                new_lines_and_indent(
                    &eol,
                    &indent_value,
                    initial_indent_level,
                    indent_level,
                    number_line_breaks,
                )
            } else {
                String::new()
            };
            second = scanner.next_token(keep_lines);
            number_line_breaks = second.line_breaks;
            has_error = second.has_error;
        }

        if second.kind == FormatToken::CloseBrace {
            if first_token != FormatToken::OpenBrace {
                indent_level -= 1;
            }
            if keep_lines && number_line_breaks > 0
                || !keep_lines && first_token != FormatToken::OpenBrace
            {
                replace_content = new_lines_and_indent(
                    &eol,
                    &indent_value,
                    initial_indent_level,
                    indent_level,
                    number_line_breaks,
                );
            } else if keep_lines {
                replace_content = " ".to_owned();
            }
        } else if second.kind == FormatToken::CloseBracket {
            if first_token != FormatToken::OpenBracket {
                indent_level -= 1;
            }
            if keep_lines && number_line_breaks > 0
                || !keep_lines && first_token != FormatToken::OpenBracket
            {
                replace_content = new_lines_and_indent(
                    &eol,
                    &indent_value,
                    initial_indent_level,
                    indent_level,
                    number_line_breaks,
                );
            } else if keep_lines {
                replace_content = " ".to_owned();
            }
        } else {
            match first_token {
                FormatToken::OpenBracket | FormatToken::OpenBrace => {
                    indent_level += 1;
                    if keep_lines && number_line_breaks > 0 || !keep_lines {
                        replace_content = new_lines_and_indent(
                            &eol,
                            &indent_value,
                            initial_indent_level,
                            indent_level,
                            number_line_breaks,
                        );
                    } else {
                        replace_content = " ".to_owned();
                    }
                }
                FormatToken::Comma => {
                    if keep_lines && number_line_breaks > 0 || !keep_lines {
                        replace_content = new_lines_and_indent(
                            &eol,
                            &indent_value,
                            initial_indent_level,
                            indent_level,
                            number_line_breaks,
                        );
                    } else {
                        replace_content = " ".to_owned();
                    }
                }
                FormatToken::LineComment => {
                    replace_content = new_lines_and_indent(
                        &eol,
                        &indent_value,
                        initial_indent_level,
                        indent_level,
                        number_line_breaks,
                    );
                }
                FormatToken::BlockComment => {
                    if number_line_breaks > 0 {
                        replace_content = new_lines_and_indent(
                            &eol,
                            &indent_value,
                            initial_indent_level,
                            indent_level,
                            number_line_breaks,
                        );
                    } else if !needs_line_break {
                        replace_content = " ".to_owned();
                    }
                }
                FormatToken::Colon => {
                    if keep_lines && number_line_breaks > 0 {
                        replace_content = new_lines_and_indent(
                            &eol,
                            &indent_value,
                            initial_indent_level,
                            indent_level,
                            number_line_breaks,
                        );
                    } else if !needs_line_break {
                        replace_content = " ".to_owned();
                    }
                }
                FormatToken::String => {
                    if keep_lines && number_line_breaks > 0 {
                        replace_content = new_lines_and_indent(
                            &eol,
                            &indent_value,
                            initial_indent_level,
                            indent_level,
                            number_line_breaks,
                        );
                    } else if second.kind == FormatToken::Colon && !needs_line_break {
                        replace_content = String::new();
                    }
                }
                FormatToken::Null
                | FormatToken::True
                | FormatToken::False
                | FormatToken::Number
                | FormatToken::CloseBrace
                | FormatToken::CloseBracket => {
                    if keep_lines && number_line_breaks > 0 {
                        replace_content = new_lines_and_indent(
                            &eol,
                            &indent_value,
                            initial_indent_level,
                            indent_level,
                            number_line_breaks,
                        );
                    } else if (second.kind == FormatToken::LineComment
                        || second.kind == FormatToken::BlockComment)
                        && !needs_line_break
                    {
                        replace_content = " ".to_owned();
                    } else if second.kind != FormatToken::Comma && second.kind != FormatToken::Eof {
                        has_error = true;
                    }
                }
                FormatToken::Unknown => {
                    has_error = true;
                }
                FormatToken::Eof => {}
            }
            if number_line_breaks > 0
                && (second.kind == FormatToken::LineComment
                    || second.kind == FormatToken::BlockComment)
            {
                replace_content = new_lines_and_indent(
                    &eol,
                    &indent_value,
                    initial_indent_level,
                    indent_level,
                    number_line_breaks,
                );
            }
        }

        if second.kind == FormatToken::Eof {
            if keep_lines && number_line_breaks > 0 {
                replace_content = new_lines_and_indent(
                    &eol,
                    &indent_value,
                    initial_indent_level,
                    indent_level,
                    number_line_breaks,
                );
            } else {
                replace_content = if insert_final_newline {
                    eol.clone()
                } else {
                    String::new()
                };
            }
        }

        let second_token_start = second.start + format_text_start;
        add_edit(
            &mut edit_operations,
            document_text,
            first_token_end,
            second_token_start,
            &replace_content,
            range_bounds,
            has_error,
        );
        first = second;
    }

    edit_operations
}

fn new_lines_and_indent(
    eol: &str,
    indent_value: &str,
    initial_indent_level: i32,
    indent_level: i32,
    number_line_breaks: usize,
) -> String {
    let depth = (initial_indent_level + indent_level).max(0) as usize;
    if number_line_breaks > 1 {
        return format!(
            "{}{}",
            eol.repeat(number_line_breaks),
            indent_value.repeat(depth)
        );
    }
    format!("{}{}", eol, indent_value.repeat(depth))
}

fn add_edit(
    edit_operations: &mut Vec<TextEdit>,
    document_text: &str,
    start_offset: usize,
    end_offset: usize,
    content: &str,
    range: Option<(usize, usize)>,
    has_error: bool,
) {
    if has_error {
        return;
    }
    if let Some((range_start, range_end)) = range
        && !(start_offset < range_end && end_offset > range_start)
    {
        return;
    }
    if document_text.get(start_offset..end_offset) != Some(content) {
        edit_operations.push(TextEdit {
            offset: start_offset,
            length: end_offset.saturating_sub(start_offset),
            content: content.to_owned(),
        });
    }
}

fn compute_indent_level(content: &str, options: &FormattingOptions) -> i32 {
    let tab_size = if options.tab_size == 0 {
        4
    } else {
        options.tab_size
    };
    let mut chars = 0usize;
    for byte in content.bytes() {
        match byte {
            b' ' => chars += 1,
            b'\t' => chars += tab_size,
            _ => break,
        }
    }
    (chars / tab_size) as i32
}

fn get_eol(options: &FormattingOptions, text: &str) -> String {
    let bytes = text.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        match *byte {
            b'\r' => {
                if index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
                    return "\r\n".to_owned();
                }
                return "\r".to_owned();
            }
            b'\n' => return "\n".to_owned(),
            _ => {}
        }
    }
    options.eol.clone()
}
