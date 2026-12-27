//! Names between systems. Linux's can have any byte; what Windows does not allow in one
//! takes there the place that Cygwin, SMB and WSL give it: `U+F000` and the character.

use super::wire::{Fault, PATH, Result};

/// The names of a path, each one checked: nothing that leads elsewhere.
pub fn parts(path: &[u8]) -> Result<impl Iterator<Item = &[u8]>> {
    let ok = path.len() <= PATH
        && !path.contains(&0)
        && (path.is_empty() || path.split(|b| *b == b'/').all(|n| !matches!(n, b"" | b"." | b"..")));
    if !ok {
        return Err(Fault::BadName);
    }
    Ok(path.split(|b| *b == b'/').filter(|n| !n.is_empty()))
}

/// `name` in the folder `dir`.
pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut p = dir.to_vec();
    if !p.is_empty() {
        p.push(b'/');
    }
    p.extend(name);
    p
}

/// A name of the protocol as Windows can have it.
#[cfg(any(windows, test, fuzzing))]
pub fn to_windows(name: &[u8]) -> Result<String> {
    let name = std::str::from_utf8(name).map_err(|_| Fault::BadName)?;
    // Devices, whatever comes after the dot.
    let stem = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    let numbered = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| n.chars().count() == 1 && n != "0");
    if numbered || matches!(&*stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return Err(Fault::BadName);
    }
    let last = name.chars().count().saturating_sub(1);
    Ok(name
        .chars()
        .enumerate()
        .map(|(i, c)| match c {
            '\u{1}'..='\u{1f}' | '<' | '>' | ':' | '"' | '|' | '?' | '*' | '\\' => moved(c),
            ' ' | '.' if i == last => moved(c),
            _ => c,
        })
        .collect())
}

#[cfg(any(windows, test, fuzzing))]
fn moved(c: char) -> char {
    char::from_u32(0xf000 + c as u32).expect("a private character")
}

/// The other way.
#[cfg(any(windows, test, fuzzing))]
pub fn from_windows(name: &str) -> Vec<u8> {
    let back = |c: char| match c {
        '\u{f001}'..='\u{f07f}' => char::from(c as u8),
        _ => c,
    };
    name.chars().map(back).collect::<String>().into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_stay_inside() {
        let ok = |p: &[u8]| parts(p).map(|p| p.count());
        assert_eq!(ok(b""), Ok(0));
        assert_eq!(ok(b"a/b c/\xff"), Ok(3));
        let long = vec![b'a'; PATH + 1];
        for p in [&b"/a"[..], b"a/", b"a//b", b"..", b"a/../b", b"a/.", b"a\0", &long] {
            assert_eq!(ok(p), Err(Fault::BadName), "{p:?}");
        }
        assert_eq!(join(b"", b"a"), b"a");
        assert_eq!(join(b"a", b"b"), b"a/b");
    }

    #[test]
    fn windows_names() {
        for n in ["a:b", "what?.txt", "ends.", "ends ", "..x", r"a\b", "año", "com", "COM10"] {
            let w = to_windows(n.as_bytes()).unwrap();
            assert!(!w.contains([':', '?', '\\']) && !w.ends_with(['.', ' ']), "{w}");
            assert_eq!(from_windows(&w), n.as_bytes());
        }
        assert_eq!(to_windows(b"a b.txt").unwrap(), "a b.txt");
        for n in [&b"nul"[..], b"Con.txt", b"com1", b"LPT9.x", b"\xff"] {
            assert_eq!(to_windows(n), Err(Fault::BadName), "{n:?}");
        }
    }
}
