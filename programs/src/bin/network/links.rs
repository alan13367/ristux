//! The links in a page or a style sheet, for `wget -r`, `-p`, and `-k`.

use std::ops::Range;

use ristux_programs::http::url::Url;

#[derive(Debug)]
pub struct Link {
    pub url: Url,
    /// Where it stands in the page.
    pub place: Range<usize>,
    /// Whether the page does not look right without it.
    pub is_part: bool,
    /// Whether it stands between quotes, or needs some.
    pub has_quotes: bool,
    /// Links of `<base>` are only taken out.
    pub is_base: bool,
}

/// Replaces `&amp;` and the like.
fn plain(text: &str) -> String {
    let mut result = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        result.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.find(';').filter(|end| *end < 10);
        let found = end.and_then(|end| {
            let letter = match &rest[1..end] {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                name => {
                    let number = name.strip_prefix('#')?;
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(digits) => u32::from_str_radix(digits, 16).ok()?,
                        None => number.parse().ok()?,
                    };
                    char::from_u32(code)?
                }
            };
            Some((letter, end))
        });
        match found {
            Some((letter, end)) => {
                result.push(letter);
                rest = &rest[end + 1..];
            }
            None => {
                result.push('&');
                rest = &rest[1..];
            }
        }
    }
    result + rest
}

struct Finder<'a> {
    page: &'a [u8],
    base: Url,
    links: Vec<Link>,
}

impl Finder<'_> {
    fn add(&mut self, place: Range<usize>, is_part: bool, has_quotes: bool) {
        let text = String::from_utf8_lossy(&self.page[place.clone()]);
        let text = plain(text.trim());
        let scheme = text.split(':').next().unwrap_or_default();
        let is_other = text.contains(':')
            && !text.contains("://")
            && scheme.bytes().all(|it| it.is_ascii_alphanumeric());
        if text.is_empty() || text.starts_with('#') || is_other {
            return;
        }
        if let Ok(url) = self.base.join(&text)
            && matches!(url.scheme.as_str(), "http" | "https")
        {
            self.links.push(Link {
                url,
                place,
                is_part,
                has_quotes,
                is_base: false,
            });
        }
    }

    /// `url(...)` and `@import "..."` in a style sheet.
    fn style(&mut self, range: Range<usize>) {
        let page = self.page;
        let mut at = range.start;
        while at < range.end {
            let rest = &page[at..range.end];
            if rest.starts_with(b"/*") {
                let end = rest.windows(2).skip(2).position(|it| it == b"*/");
                at += end.map_or(rest.len(), |end| end + 4);
                continue;
            }
            let is_url = rest.len() > 4 && rest[..4].eq_ignore_ascii_case(b"url(");
            let is_import = rest.len() > 7 && rest[..7].eq_ignore_ascii_case(b"@import");
            if !is_url && !is_import {
                at += 1;
                continue;
            }
            at += if is_url { 4 } else { 7 };
            while at < range.end && page[at].is_ascii_whitespace() {
                at += 1;
            }
            let quote = page
                .get(at)
                .copied()
                .filter(|it| matches!(it, b'"' | b'\''));
            if quote.is_none() && !is_url {
                continue;
            }
            let start = at + usize::from(quote.is_some());
            let is_end = |it: &u8| Some(*it) == quote || quote.is_none() && *it == b')';
            let Some(len) = page[start.min(range.end)..range.end]
                .iter()
                .position(is_end)
            else {
                return;
            };
            self.add(start..start + len, true, true);
            at = start + len;
        }
    }

    fn page(&mut self) {
        let page = self.page;
        let mut at = 0;
        while let Some(next) = page[at..].iter().position(|it| *it == b'<') {
            at += next + 1;
            if page[at..].starts_with(b"!--") {
                let end = page[at..].windows(3).position(|it| it == b"-->");
                at += end.map_or(page.len() - at, |end| end + 3);
                continue;
            }
            let len = page[at..].iter().position(|it| !it.is_ascii_alphanumeric());
            let tag = page[at..at + len.unwrap_or(0)].to_ascii_lowercase();
            if tag.is_empty() {
                continue;
            }
            at += tag.len();
            let mut attributes: Vec<(Vec<u8>, Range<usize>, bool)> = Vec::new();
            loop {
                while page
                    .get(at)
                    .is_some_and(|it| it.is_ascii_whitespace() || *it == b'/')
                {
                    at += 1;
                }
                if page.get(at).is_none_or(|it| matches!(it, b'>' | b'<')) {
                    break;
                }
                let start = at;
                while page
                    .get(at)
                    .is_some_and(|it| !it.is_ascii_whitespace() && !b"=></".contains(it))
                {
                    at += 1;
                }
                let name = page[start..at].to_ascii_lowercase();
                while page.get(at).is_some_and(u8::is_ascii_whitespace) {
                    at += 1;
                }
                if page.get(at) != Some(&b'=') {
                    // A name without a value, or something that is none at all
                    at += usize::from(at == start);
                    continue;
                }
                at += 1;
                while page.get(at).is_some_and(u8::is_ascii_whitespace) {
                    at += 1;
                }
                let quote = page
                    .get(at)
                    .copied()
                    .filter(|it| matches!(it, b'"' | b'\''));
                at += usize::from(quote.is_some());
                let is_end = |it: &u8| match quote {
                    Some(quote) => *it == quote,
                    None => it.is_ascii_whitespace() || *it == b'>',
                };
                let len = page[at..]
                    .iter()
                    .position(is_end)
                    .unwrap_or(page.len() - at);
                attributes.push((name, at..at + len, quote.is_some()));
                at = (at + len + usize::from(quote.is_some())).min(page.len());
            }
            self.tag(&tag, &attributes);
            // What is in these is no text of the page.
            if tag == b"script" || tag == b"style" {
                let end = [b"</".as_slice(), &tag].concat();
                let is_end = |it: &[u8]| it.eq_ignore_ascii_case(&end);
                let len = page[at..]
                    .windows(end.len())
                    .position(is_end)
                    .unwrap_or(page.len() - at);
                if tag == b"style" {
                    self.style(at..at + len);
                }
                at += len;
            }
        }
    }

    fn tag(&mut self, tag: &[u8], attributes: &[(Vec<u8>, Range<usize>, bool)]) {
        let page = self.page;
        let find = |name: &[u8]| attributes.iter().find(|it| it.0 == name).cloned();
        let text = |name: &[u8]| {
            let place = find(name).map(|it| it.1).unwrap_or_default();
            String::from_utf8_lossy(&page[place]).to_lowercase()
        };
        if tag == b"base" {
            if let Some((_, place, has_quotes)) = find(b"href")
                && let Ok(url) = self
                    .base
                    .join(&plain(&String::from_utf8_lossy(&page[place.clone()])))
            {
                self.base = url.clone();
                self.links.push(Link {
                    url,
                    place,
                    is_part: false,
                    has_quotes,
                    is_base: true,
                });
            }
            return;
        }
        if tag == b"meta" {
            // `<meta http-equiv=refresh content="5; url=other.html">`
            if let Some((_, place, has_quotes)) = find(b"content")
                && text(b"http-equiv") == "refresh"
                && let Some(at) = text(b"content").find("url=")
            {
                self.add(place.start + at + 4..place.end, false, has_quotes);
            }
            return;
        }
        for (name, place, has_quotes) in attributes {
            let (is_link, is_part) = match (tag, name.as_slice()) {
                (b"a" | b"area", b"href") => (true, false),
                (b"link", b"href") => {
                    let kind = text(b"rel");
                    (true, kind.contains("stylesheet") || kind.contains("icon"))
                }
                (b"frame" | b"iframe", b"src") => (true, true),
                (
                    b"img" | b"script" | b"input" | b"embed" | b"source" | b"audio" | b"video"
                    | b"track",
                    b"src",
                ) => (true, true),
                (b"video", b"poster") | (b"object", b"data") | (_, b"background") => (true, true),
                (b"img" | b"source", b"srcset") => {
                    // `small.png 1x, big.png 2x`
                    let mut at = place.start;
                    for part in page[place.clone()].split(|it| *it == b',') {
                        let empty = part
                            .iter()
                            .take_while(|it| it.is_ascii_whitespace())
                            .count();
                        let len = part[empty..]
                            .iter()
                            .take_while(|it| !it.is_ascii_whitespace())
                            .count();
                        self.add(at + empty..at + empty + len, true, true);
                        at += part.len() + 1;
                    }
                    continue;
                }
                (_, b"style") => {
                    self.style(place.clone());
                    continue;
                }
                _ => continue,
            };
            if is_link {
                self.add(place.clone(), is_part, *has_quotes);
            }
        }
    }
}

pub fn find(page: &[u8], url: &Url, is_style: bool) -> Vec<Link> {
    let mut finder = Finder {
        page,
        base: url.clone(),
        links: Vec::new(),
    };
    match is_style {
        true => finder.style(0..page.len()),
        false => finder.page(),
    }
    finder.links
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(page: &str, is_style: bool) -> Vec<String> {
        let url = Url::parse("http://a.b/dir/page.html").unwrap();
        let links = find(page.as_bytes(), &url, is_style);
        links
            .iter()
            .map(|it| format!("{}{}", it.url.path, if it.is_part { "!" } else { "" }))
            .collect()
    }

    #[test]
    fn pages() {
        let page = "<A HREF=one.html>1</a><!-- <a href=no> --><img alt='>' src=\"/p.png?a&amp;b\">\
            <a href='mailto:x@y'>m</a><a href='#x'>x</a><script>'<a href=no2>'</script>\
            <link rel=stylesheet href=s.css><div style='background: url(b.png)'>\
            <img srcset='s.png 1x, l.png 2x'><meta http-equiv=Refresh content='1; URL=next.html'>";
        let expected = [
            "/dir/one.html",
            "/p.png?a&b!",
            "/dir/s.css!",
            "/dir/b.png!",
            "/dir/s.png!",
            "/dir/l.png!",
            "/dir/next.html",
        ];
        assert_eq!(all(page, false), expected);
        assert_eq!(all("<base href='/x/'><a href=y>", false), ["/x/", "/x/y"]);
        assert_eq!(
            all(
                "@import 'a.css'; /* url(no) */ x { y: url( \"b.png\" ) }",
                true
            ),
            ["/dir/a.css!", "/dir/b.png!"]
        );
    }

    #[test]
    fn damaged_pages() {
        let page =
            b"<a href='x\"><img src=<style>url(<a b=c d <!-- <base href=><meta content=url=x/><a =";
        for from in 0..page.len() {
            for to in from..=page.len() {
                let url = Url::parse("http://a.b/").unwrap();
                find(&page[from..to], &url, false);
                find(&page[from..to], &url, true);
            }
        }
    }
}
