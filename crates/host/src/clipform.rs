//! The forms of a copy ([`glidedesk_proto::clip`]) as RDP clients exchange them: text as
//! `CF_UNICODETEXT`, formatted text as `HTML Format`, pictures as `CF_DIB`.

use glidedesk_proto::clip::Form;
use ironrdp_cliprdr::pdu::{
    ClipboardFormat, ClipboardFormatId, ClipboardFormatName, FormatDataResponse,
};
use ironrdp_cliprdr_format::{bitmap, html};

/// The number we give `HTML Format` (each side has its own for the formats with a name).
const HTML_ID: ClipboardFormatId = ClipboardFormatId(0xC0A1);

/// Our list of formats for a copy in these forms.
pub fn offer(forms: impl IntoIterator<Item = Form>) -> Vec<ClipboardFormat> {
    forms
        .into_iter()
        .map(|f| match f {
            Form::Text => ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
            Form::Html => ClipboardFormat::new(HTML_ID).with_name(ClipboardFormatName::HTML),
            Form::Png => ClipboardFormat::new(ClipboardFormatId::CF_DIB),
        })
        .collect()
}

/// The form a client asks for by one of the numbers of [`offer`].
pub fn requested(id: ClipboardFormatId) -> Option<Form> {
    match id {
        ClipboardFormatId::CF_UNICODETEXT => Some(Form::Text),
        ClipboardFormatId::CF_DIB => Some(Form::Png),
        HTML_ID => Some(Form::Html),
        _ => None,
    }
}

/// The forms in a client's list of formats, with the client's numbers for them.
pub fn offered(formats: &[ClipboardFormat]) -> Vec<(Form, ClipboardFormatId)> {
    let mut found = Vec::new();
    for f in formats {
        let form = if f.name().is_some_and(|n| *n == ClipboardFormatName::HTML) {
            Form::Html
        } else {
            match f.id() {
                ClipboardFormatId::CF_UNICODETEXT => Form::Text,
                ClipboardFormatId::CF_DIB => Form::Png,
                _ => continue,
            }
        };
        if !found.iter().any(|(have, _)| *have == form) {
            found.push((form, f.id()));
        }
    }
    found
}

/// Our data (UTF-8 or a PNG) as a client wants it.
pub fn encode(form: Form, data: &[u8]) -> FormatDataResponse<'static> {
    match form {
        Form::Text => FormatDataResponse::new_unicode_string(&String::from_utf8_lossy(data)),
        Form::Html => {
            let mut cf = html::plain_html_to_cf_html(&String::from_utf8_lossy(data)).into_bytes();
            cf.push(0);
            FormatDataResponse::new_data(cf)
        }
        Form::Png => match bitmap::png_to_cf_dib(data) {
            Ok(dib) => FormatDataResponse::new_data(dib),
            Err(_) => FormatDataResponse::new_error(),
        },
    }
}

/// A client's data as UTF-8 or a PNG.
pub fn decode(form: Form, data: &[u8]) -> Option<Vec<u8>> {
    match form {
        Form::Text => FormatDataResponse::new_data(data)
            .to_unicode_string()
            .ok()
            .map(|t| t.trim_end_matches('\0').as_bytes().to_vec()),
        Form::Html => {
            let end = data.iter().rposition(|&b| b != 0)? + 1;
            let fragment = html::cf_html_to_plain_html(&data[..end]).ok()?;
            Some(fragment.as_bytes().to_vec())
        }
        Form::Png => bitmap::dib_to_png(data).ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_round_trips() {
        for (form, data) in [(Form::Text, "canción €"), (Form::Html, "<b>canción</b> €")] {
            let sent = encode(form, data.as_bytes());
            assert_eq!(decode(form, sent.data()).as_deref(), Some(data.as_bytes()));
        }
        let picture = glidedesk_proto::clip::Picture {
            width: 3,
            height: 2,
            rgba: [[200, 100, 50, 255]; 6].concat(),
        };
        let sent = encode(Form::Png, &picture.to_png().unwrap());
        let back = decode(Form::Png, sent.data()).unwrap();
        assert_eq!(
            glidedesk_proto::clip::Picture::from_png(&back),
            Some(picture)
        );
    }

    #[test]
    fn formats_round_trip() {
        let all = [Form::Text, Form::Html, Form::Png];
        let list = offer(all);
        let found = offered(&list);
        assert_eq!(found.iter().map(|(f, _)| *f).collect::<Vec<_>>(), all);
        for (form, id) in found {
            assert_eq!(requested(id), Some(form));
        }
    }

    #[test]
    fn broken_data_is_refused() {
        assert_eq!(decode(Form::Html, b"\0\0"), None);
        assert_eq!(decode(Form::Html, b"StartFragment:99999999"), None);
        assert_eq!(decode(Form::Png, &[40, 0, 0]), None);
    }
}
