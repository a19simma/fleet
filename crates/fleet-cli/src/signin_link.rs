//! Finds the Claude sign-in link in the box shell output and renders it as a clickable line.
//!
//! `claude auth login` prints a long authorize URL that the terminal wraps, so a click opens
//! only the first row. The scanner joins rows that carry nothing but URL text, and
//! [`render`] prints one clickable hyperlink row, without a second plain copy of the URL. The URL carries a state value: the scanner
//! never logs or stores it beyond the one render.

const PREFIX: &str = "https://claude.com/cai/oauth/authorize?";
const MAX_URL_BYTES: usize = 4096;
const MAX_LINE_BYTES: usize = 8192;
const LABEL: &str = "Open Claude sign-in";

/// Scans filtered shell output for one authorize URL.
#[derive(Debug, Default)]
pub struct LinkScanner {
    line: String,
    url: Option<String>,
    done: bool,
}

impl LinkScanner {
    /// Feeds visible shell output. Returns the URL once its last row is known, then never again.
    pub fn feed(&mut self, bytes: &[u8]) -> Option<String> {
        if self.done {
            return None;
        }
        for &byte in bytes {
            match byte {
                b'\n' => {
                    if let Some(url) = self.end_line() {
                        return Some(self.finish(url));
                    }
                }
                b'\r' => {}
                _ if self.line.len() >= MAX_LINE_BYTES => {}
                0x21..=0x7e => self.line.push(char::from(byte)),
                _ => self.line.push(' '),
            }
        }
        if self.url.is_some() && has_inner_space(&self.line) {
            let url = self.url.take()?;
            self.line.clear();
            return Some(self.finish(url));
        }
        None
    }

    fn finish(&mut self, url: String) -> String {
        self.done = true;
        self.line.clear();
        url
    }

    fn end_line(&mut self) -> Option<String> {
        let line = std::mem::take(&mut self.line);
        let text = line.trim_end();
        if let Some(url) = self.url.as_mut() {
            let continues = !text.is_empty() && !text.starts_with(' ') && !text.contains(' ');
            if continues && url.len() + text.len() <= MAX_URL_BYTES {
                url.push_str(text);
                return None;
            }
            return self.url.take();
        }
        let start = text.find(PREFIX)?;
        let rest = text.get(start..)?;
        if let Some((url, _)) = rest.split_once(' ') {
            return Some(url.to_owned());
        }
        self.url = Some(rest.to_owned());
        None
    }
}

fn has_inner_space(line: &str) -> bool {
    line.trim_start().contains(' ')
}

/// The bytes that show the link again: one OSC 8 hyperlink row labelled [`LABEL`].
/// Rows end in CR LF because the shell runs with the terminal in raw mode.
pub fn render(url: &str) -> Vec<u8> {
    format!("\r\n\x1b]8;;{url}\x1b\\{LABEL}\x1b]8;;\x1b\\\r\n").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHOLE: &str =
        "https://claude.com/cai/oauth/authorize?code=true&client_id=abc&state=s3cret";

    fn scan(chunks: &[&str]) -> Option<String> {
        let mut scanner = LinkScanner::default();
        chunks
            .iter()
            .find_map(|chunk| scanner.feed(chunk.as_bytes()))
    }

    #[test]
    fn a_url_split_across_rows_comes_back_whole() {
        let found = scan(&[
            "Browser didn't open? Use the url below\r\n\r\nhttps://claude.com/cai/oauth/auth",
            "orize?code=true&client_id=abc\r\n&state=s3",
            "cret\r\n\r\nPaste code here if prompted > ",
        ]);
        assert_eq!(found.as_deref(), Some(WHOLE));
    }

    #[test]
    fn a_url_on_one_row_with_text_after_it_ends_at_the_space() {
        let found = scan(&[&format!("open {WHOLE} to sign in\r\n")]);
        assert_eq!(found.as_deref(), Some(WHOLE));
    }

    #[test]
    fn a_url_followed_by_a_prompt_without_newline_is_found() {
        let found = scan(&[&format!("{WHOLE}\r\n"), "Paste code here > "]);
        assert_eq!(found.as_deref(), Some(WHOLE));
    }

    #[test]
    fn output_without_the_authorize_prefix_finds_nothing() {
        assert_eq!(
            scan(&["https://example.com/x?y=1\r\n\r\nhello world\r\n"]),
            None
        );
    }

    #[test]
    fn the_link_is_reported_once() {
        let mut scanner = LinkScanner::default();
        let text = format!("{WHOLE}\r\n\r\n");
        assert_eq!(scanner.feed(text.as_bytes()).as_deref(), Some(WHOLE));
        assert_eq!(scanner.feed(text.as_bytes()), None);
    }

    #[test]
    fn render_carries_one_hyperlink_and_no_plain_url() {
        let text = String::from_utf8(render(WHOLE)).expect("utf8");
        assert_eq!(
            text,
            format!("\r\n\x1b]8;;{WHOLE}\x1b\\Open Claude sign-in\x1b]8;;\x1b\\\r\n")
        );
        assert_eq!(text.matches(WHOLE).count(), 1);
        assert_eq!(text.matches("\x1b]8;;http").count(), 1);
    }
}
