//! Cookies, and the file that they are kept in.

use std::{fs, io};

use ristux_programs::{dates, path};

use crate::url::Url;

pub struct Cookie {
    domain: String,
    /// Whether it is also for the hosts below the domain.
    for_all: bool,
    path: String,
    is_secure: bool,
    is_only_http: bool,
    /// Zero for the end of the session.
    expires: i64,
    name: String,
    value: String,
}

#[derive(Default)]
pub struct Jar {
    pub is_used: bool,
    cookies: Vec<Cookie>,
}

/// Reads a date such as `Wed, 21 Oct 2027 07:28:00 GMT`, also with dashes.
pub fn date(text: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    // SAFETY: A structure of numbers and an optional pointer can be empty.
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    let (mut day, mut month, mut year) = (None, None, None);
    for word in text.split([' ', ',', '-']).filter(|word| !word.is_empty()) {
        let number = word.parse::<i32>().ok();
        let word = word.to_ascii_lowercase();
        if word.contains(':') {
            let mut numbers = word.split(':').map(|part| part.parse().unwrap_or(0));
            parts.tm_hour = numbers.next()?;
            parts.tm_min = numbers.next()?;
            parts.tm_sec = numbers.next().unwrap_or(0);
        } else if let Some(number) = number {
            if day.is_none() {
                day = Some(number)
            } else {
                year = Some(number)
            }
        } else if let Some(at) = MONTHS.iter().position(|name| word.starts_with(name)) {
            month = Some(at as i32);
        }
    }
    parts.tm_mday = day?;
    parts.tm_mon = month?;
    parts.tm_year = match year? {
        year @ 0..70 => year + 100,
        year @ 70..100 => year,
        year => year - 1900,
    };
    Some(dates::time(&mut parts, true))
}

impl Jar {
    pub fn read(&mut self, file: &[u8]) -> io::Result<()> {
        for line in fs::read_to_string(path(file))?.lines() {
            let (line, is_only_http) = match line.strip_prefix("#HttpOnly_") {
                Some(line) => (line, true),
                None => (line, false),
            };
            let fields: Vec<&str> = line.split('\t').collect();
            let [domain, for_all, path, is_secure, expires, name, value] = fields[..] else {
                continue;
            };
            if line.starts_with('#') {
                continue;
            }
            self.cookies.push(Cookie {
                domain: domain.trim_start_matches('.').to_ascii_lowercase(),
                for_all: for_all == "TRUE",
                path: path.to_owned(),
                is_secure: is_secure == "TRUE",
                is_only_http,
                expires: expires.parse().unwrap_or(0),
                name: name.to_owned(),
                value: value.to_owned(),
            });
        }
        Ok(())
    }

    pub fn text(&self) -> String {
        let mut text = String::from("# Netscape HTTP Cookie File\n\n");
        let flag = |value: bool| if value { "TRUE" } else { "FALSE" };
        for cookie in self.cookies.iter().rev() {
            text += &format!(
                "{}{}{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                if cookie.is_only_http {
                    "#HttpOnly_"
                } else {
                    ""
                },
                if cookie.for_all { "." } else { "" },
                cookie.domain,
                flag(cookie.for_all),
                cookie.path,
                flag(cookie.is_secure),
                cookie.expires,
                cookie.name,
                cookie.value
            );
        }
        text
    }

    /// Takes the text of a `Set-Cookie` field.
    pub fn set(&mut self, url: &Url, text: &str, now: i64) {
        let mut parts = text.split(';').map(str::trim);
        let Some((name, value)) = parts.next().and_then(|part| part.split_once('=')) else {
            return;
        };
        let host = url.host.to_ascii_lowercase();
        let directory = url.path.split('?').next().unwrap_or("/");
        let directory = match directory.rfind('/') {
            Some(0) | None => "/",
            Some(at) => &directory[..at],
        };
        let mut cookie = Cookie {
            domain: host.clone(),
            for_all: false,
            path: directory.to_owned(),
            is_secure: false,
            is_only_http: false,
            expires: 0,
            name: name.trim().to_owned(),
            value: value.trim().to_owned(),
        };
        let mut has_age = false;
        for part in parts {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "domain" if !value.is_empty() => {
                    let domain = value.trim_start_matches('.').to_ascii_lowercase();
                    // Nobody may set cookies for others, or for all names with the same ending.
                    let is_below = host == domain
                        || host.ends_with(&format!(".{domain}")) && domain.contains('.');
                    if !is_below {
                        return;
                    }
                    cookie.for_all = host.parse::<std::net::IpAddr>().is_err();
                    cookie.domain = domain;
                }
                "path" if value.starts_with('/') => cookie.path = value.to_owned(),
                "secure" => cookie.is_secure = true,
                "httponly" => cookie.is_only_http = true,
                "max-age" => {
                    if let Ok(age) = value.parse::<i64>() {
                        has_age = true;
                        cookie.expires = if age > 0 { now.saturating_add(age) } else { 1 };
                    }
                }
                "expires" if !has_age => cookie.expires = date(value).unwrap_or(0).max(0),
                _ => {}
            }
        }
        if cookie.is_secure && url.scheme != "https" {
            return;
        }
        let is_same = |old: &Cookie| {
            old.name == cookie.name && old.domain == cookie.domain && old.path == cookie.path
        };
        self.cookies.retain(|old| !is_same(old));
        if cookie.expires == 0 || cookie.expires > now {
            self.cookies.push(cookie);
        }
    }

    /// The cookies for a request.
    pub fn get(&self, url: &Url, now: i64) -> Option<String> {
        let host = url.host.to_ascii_lowercase();
        let own = url.path.split('?').next().unwrap_or("/");
        let is_for = |cookie: &&Cookie| {
            let is_host = host == cookie.domain
                || cookie.for_all && host.ends_with(&format!(".{}", cookie.domain));
            let start = cookie.path.trim_end_matches('/');
            let is_path = own
                .strip_prefix(start)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
            let is_alive = cookie.expires == 0 || cookie.expires > now;
            is_host && is_path && is_alive && (!cookie.is_secure || url.scheme == "https")
        };
        let mut cookies: Vec<&Cookie> = self.cookies.iter().filter(is_for).collect();
        cookies.sort_by_key(|cookie| std::cmp::Reverse(cookie.path.len()));
        let texts: Vec<String> = cookies
            .iter()
            .map(|cookie| format!("{}={}", cookie.name, cookie.value))
            .collect();
        (!texts.is_empty()).then(|| texts.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookies() {
        assert_eq!(date("Thu, 01 Jan 1970 00:01:00 GMT"), Some(60));
        assert_eq!(date("Wed, 21-Oct-2015 07:28:00 GMT"), Some(1_445_412_480));
        let mut jar = Jar::default();
        let url = Url::parse("http://www.a.org/x/y").unwrap();
        jar.set(&url, "a=1; Path=/", 100);
        jar.set(&url, "b=2; Domain=a.org; Max-Age=10", 100);
        jar.set(&url, "c=3; Domain=b.org", 100);
        jar.set(&url, "d=4; Secure", 100);
        jar.set(&url, "e=5; Domain=org", 100);
        assert_eq!(jar.get(&url, 105).as_deref(), Some("b=2; a=1"));
        assert_eq!(jar.get(&url, 111).as_deref(), Some("a=1"));
        let other = Url::parse("http://a.org/x/z").unwrap();
        assert_eq!(jar.get(&other, 105).as_deref(), Some("b=2"));
        jar.set(&url, "a=; Path=/; Max-Age=0", 100);
        assert_eq!(jar.get(&url, 111), None);
    }
}
