// SPDX-License-Identifier: GPL-3.0-or-later
//! The HTML part of the hub's e-mails, made from their text part so the two never say different things.
//!
//! A text is paragraphs split by a blank line. A paragraph that is one word is the code (a big box), or a link when
//! it is an `ondaero://` or `https://` address (a button, the address under it); a link may also end a paragraph.
//! Lines "1. …" make a numbered list. The closing "If …" paragraph is the quiet note. Everything is escaped: a hub's
//! or a person's name is shown, never read as HTML. The logo is the message's inline image `cid:logo`.

/// The logo the HTML shows: an inline image of the message, `Content-ID: <logo>`.
pub const LOGO: &[u8] = include_bytes!("mail-logo.png");

/// `subject` and `text` as an e-mail's HTML.
pub fn html(subject: &str, text: &str) -> String {
    let paragraphs: Vec<&str> = text
        .split("\n\n")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let preheader = paragraphs
        .first()
        .map(|first| first.lines().collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    let mut body = String::new();
    for (at, paragraph) in paragraphs.iter().enumerate() {
        let last = at + 1 == paragraphs.len();
        body.push_str(&block(paragraph, last));
    }
    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="color-scheme" content="light dark">
<meta name="supported-color-schemes" content="light dark">
<title>{title}</title>
<style>
@media (prefers-color-scheme: dark) {{
  .page {{ background: #0b0c0f !important; }}
  .card {{ background: #16181d !important; border-color: #262a31 !important; }}
  .ink, .ink a {{ color: #f2f3f5 !important; }}
  .soft {{ color: #a3a8b3 !important; }}
  .code {{ background: #0f1115 !important; border-color: #2c313a !important; color: #ffffff !important; }}
  .button {{ background: #f2f3f5 !important; color: #0b0c0f !important; }}
  .rule {{ border-color: #262a31 !important; }}
}}
@media (max-width: 520px) {{
  .card {{ padding: 28px 22px !important; }}
  .code {{ font-size: 26px !important; letter-spacing: 3px !important; }}
}}
</style>
</head>
<body class="page" style="margin:0;padding:0;background:#f3f4f6;">
<div style="display:none;max-height:0;overflow:hidden;opacity:0;color:transparent;">{preheader}</div>
<table role="presentation" class="page" width="100%" cellpadding="0" cellspacing="0" style="background:#f3f4f6;">
<tr><td align="center" style="padding:32px 12px;">
<table role="presentation" width="100%" cellpadding="0" cellspacing="0" style="max-width:520px;">
<tr><td style="padding:0 4px 18px 4px;">
<table role="presentation" cellpadding="0" cellspacing="0"><tr>
<td style="vertical-align:middle;"><img src="cid:logo" width="32" height="32" alt="" style="display:block;border:0;border-radius:8px;"></td>
<td class="ink" style="vertical-align:middle;padding-left:10px;font:600 17px/1 -apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;color:#111318;">Ondaero</td>
</tr></table>
</td></tr>
<tr><td class="card" style="background:#ffffff;border:1px solid #e5e7eb;border-radius:16px;padding:36px 34px;">
<h1 class="ink" style="margin:0 0 18px 0;font:700 22px/1.3 -apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;color:#111318;">{title}</h1>
{body}</td></tr>
<tr><td class="soft" style="padding:18px 6px 0 6px;font:13px/1.5 -apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;color:#6b7280;text-align:center;">
Ondaero — your tasks and notes on every device.<br>Nobody from Ondaero will ever ask you for a code.
</td></tr>
</table>
</td></tr>
</table>
</body>
</html>
"#,
        title = escape(subject),
        preheader = escape(&preheader),
    )
}

const TEXT: &str =
    "margin:0 0 16px 0;font:15px/1.6 -apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;color:#111318;";
const NOTE: &str = "margin:8px 0 0 0;padding-top:16px;border-top:1px solid #eceef1;font:13px/1.55 -apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;color:#6b7280;";

/// One paragraph of the text as HTML; `last`: the closing one.
fn block(paragraph: &str, last: bool) -> String {
    let lines: Vec<&str> = paragraph.lines().map(str::trim).collect();
    if let [only] = lines.as_slice() {
        if is_link(only) {
            return button(only);
        }
        if is_code(only) {
            return code(only);
        }
    }
    if lines.iter().all(|line| numbered(line).is_some()) {
        let items: String = lines
            .iter()
            .filter_map(|line| numbered(line))
            .map(|item| format!(r#"<li style="margin:0 0 6px 0;">{}</li>"#, inline(item)))
            .collect();
        return format!(
            r#"<ol class="ink" style="margin:0 0 16px 0;padding-left:22px;font:15px/1.6 -apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;color:#111318;">{items}</ol>
"#
        );
    }
    if let [first @ .., link] = lines.as_slice()
        && !first.is_empty()
        && is_link(link)
    {
        return format!("{}{}", text(&first.join("\n"), false), button(link));
    }
    text(paragraph, last && paragraph.starts_with("If "))
}

fn text(paragraph: &str, note: bool) -> String {
    let html = paragraph
        .lines()
        .map(|line| escape(line.trim()))
        .collect::<Vec<_>>()
        .join("<br>");
    let (class, style) = if note { ("soft rule", NOTE) } else { ("ink", TEXT) };
    format!("<p class=\"{class}\" style=\"{style}\">{html}</p>\n")
}

fn code(code: &str) -> String {
    let long = code.len() > 16;
    let size = if long { "16px" } else { "30px" };
    let spacing = if long { "0" } else { "5px" };
    format!(
        r#"<div class="code" style="margin:4px 0 20px 0;padding:18px 16px;border:1px solid #e5e7eb;border-radius:12px;background:#f6f7f9;text-align:center;font:700 {size}/1.3 'SF Mono',Menlo,Consolas,'Liberation Mono',monospace;letter-spacing:{spacing};color:#111318;word-break:break-all;">{}</div>
"#,
        escape(code)
    )
}

fn button(link: &str) -> String {
    let link = escape(link);
    format!(
        r#"<table role="presentation" cellpadding="0" cellspacing="0" style="margin:4px 0 8px 0;"><tr><td class="button" style="border-radius:10px;background:#111318;">
<a href="{link}" class="button" style="display:inline-block;padding:12px 22px;font:600 15px/1 -apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;color:#ffffff;text-decoration:none;border-radius:10px;background:#111318;">Open in Ondaero</a>
</td></tr></table>
<p class="soft" style="margin:0 0 16px 0;font:12px/1.5 -apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;color:#6b7280;word-break:break-all;">{link}</p>
"#
    )
}

/// A list item: a code at its end ("Enter this code: ABCD-EFGH") is set apart.
fn inline(item: &str) -> String {
    match item.rsplit_once(": ") {
        Some((before, tail)) if is_code(tail) => format!(
            r#"{}: <b style="font-family:'SF Mono',Menlo,Consolas,monospace;letter-spacing:1px;">{}</b>"#,
            escape(before),
            escape(tail)
        ),
        _ => escape(item),
    }
}

/// "2. Choose Join a hub" → "Choose Join a hub".
fn numbered(line: &str) -> Option<&str> {
    let (number, rest) = line.split_once(". ")?;
    (!number.is_empty() && number.chars().all(|c| c.is_ascii_digit())).then_some(rest)
}

fn is_link(word: &str) -> bool {
    (word.starts_with("ondaero://") || word.starts_with("https://")) && !word.contains(char::is_whitespace)
}

/// One word that is a code, not a word of a sentence: capitals and digits (`ABCD-EFGH`, `482913`), or a long
/// URL-safe token with digits in it (a workspace invitation's).
fn is_code(word: &str) -> bool {
    let short = (4..=24).contains(&word.len())
        && word
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '-')
        && word.chars().any(|c| c.is_ascii_alphanumeric());
    let token = (16..=64).contains(&word.len())
        && word.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && word.chars().any(|c| c.is_ascii_digit());
    short || token
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_is_a_box_and_the_closing_if_is_the_note() {
        let page = html(
            "Your Ondaero sign-in code",
            "Your code for signing in to Ondaero:\n\n482913\n\nEnter it in the Ondaero app. It works once, for 10 \
             minutes.\n\nIf you did not ask for it, ignore this e-mail: nobody can sign in without the code.\n",
        );
        assert!(page.contains(r#"<div class="code""#));
        assert!(page.contains(">482913</div>"));
        assert!(page.contains(r#"<p class="soft rule""#));
        assert!(page.contains("<h1"));
        assert!(page.contains("cid:logo"));
    }

    #[test]
    fn an_invite_has_its_steps_its_code_and_its_link_as_a_button() {
        let page = html(
            "Ann <b> invited you to Ondaero",
            "Ann <b> invited you to Ondaero, on the hub \"Home\".\n\n1. Install Ondaero on your computer or phone.\n\
             2. Choose Join a hub, then I was invited.\n3. Enter this code: ABCD-EFGH-JKLM\n\nOr open this link on \
             that device:\nondaero://join?v=2&code=X\n\nThe code works once, for 7 days.\n",
        );
        assert!(page.contains("<ol"));
        assert!(page.contains(">ABCD-EFGH-JKLM</b>"));
        assert!(page.contains(r#"href="ondaero://join?v=2&amp;code=X""#));
        assert!(page.contains("Ann &lt;b&gt; invited"));
        assert!(!page.contains("Ann <b>"));
        // Not the closing "If": a plain paragraph.
        assert!(!page.contains("soft rule"));
    }

    #[test]
    fn words_of_a_sentence_are_not_codes_and_other_links_are_not_buttons() {
        assert!(!is_code("Settings"));
        assert!(!is_code("minutes."));
        assert!(!is_code("ONDAERO-like-Word"));
        assert!(is_code("482913"));
        assert!(is_code("ABCD-EFGH"));
        assert!(is_code("q2kD_8-xY0pLm4TzvS9aBcD1eF2gH3iJ4kL5mN6oP7q"));
        assert!(!is_link("javascript:alert(1)"));
        assert!(!is_link("http://example.com"));
        let page = html("x", "javascript:alert(1)");
        assert!(!page.contains("href=\"javascript"));
    }
}

/// `cargo test -- --ignored write_previews`: every e-mail the hub sends, as HTML files in target/mail-previews.
#[cfg(test)]
mod previews {
    #[test]
    #[ignore = "writes files to look at"]
    fn write_previews() {
        let letters: [(&str, &str, String); 8] = [
            ("sign-in", "Your Ondaero sign-in code", "Your code for signing in to Ondaero:\n\n482913\n\nEnter it in the Ondaero app. It works once, for 10 minutes.\n\nIf you did not ask for it, ignore this e-mail: nobody can sign in without the code.\n".into()),
            ("sign-up", "Create your Ondaero account", "Your code for creating your Ondaero account:\n\n207561\n\nEnter it in the Ondaero app. It works once, for 10 minutes.\n\nIf you did not ask for it, ignore this e-mail: no account is made without the code.\n".into()),
            ("hub-sign-in", "Your Ondaero sign-in code", "Your code for signing in to the Ondaero hub \"Home\":\n\nK7QM-ZP3X\n\nIn the Ondaero app choose Join a hub, then Code by e-mail, and enter it. It works once, for 15 minutes.\n\nIf you did not ask for it, ignore this e-mail: nobody can sign in without the code.\n".into()),
            ("new-sign-in", "New sign-in to your Ondaero account", "A device signed in to your Ondaero account: phone, Android 15.\n\nIf it was you, there is nothing to do. If not, remove it in Settings, Devices, on one of your devices.\n".into()),
            ("change-email", "Confirm your new Ondaero e-mail", "Your code for making this the e-mail of your Ondaero account:\n\n639204\n\nEnter it in the Ondaero app, in your profile. It works once, for 10 minutes.\n\nIf you did not ask for it, ignore this e-mail: nothing changes without the code.\n".into()),
            ("delete", "Delete your Ondaero account", "Your code for deleting your Ondaero account:\n\n815370\n\nEntering it deletes the account, its devices and everything only it has. It works once, for 10 minutes.\n\nIf you did not ask for it, someone has one of your devices: remove it in Settings and keep this code to yourself.\n".into()),
            ("invite", "Anna invited you to Ondaero", "Anna invited you to Ondaero, on the hub \"Studio\".\n\n1. Install Ondaero on your computer or phone.\n2. Choose Join a hub, then I was invited.\n3. Enter this code: ABCD-EFGH-JKLM\n\nOr open this link on that device:\nondaero://join?v=2&h=studio.local&c=ABCDEFGHJKLM\n\nThe code works once, for 7 days. If you did not expect this, ignore this e-mail.\n".into()),
            ("workspace", "Ondaero workspace invitation", "Open Team in your paired Ondaero app and enter the one-time workspace invitation code:\n\nq2kD_8-xY0pLm4TzvS9aBcD1eF2gH3iJ4kL5mN6oP7q\n\nIt expires in 7 days. Do not forward it. If unexpected, ignore this email.".into()),
        ];
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/mail-previews");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("logo.png"), super::LOGO).unwrap();
        let mut index = String::from(
            "<!DOCTYPE html><meta charset=utf-8><title>Ondaero e-mails</title><body style=\"margin:0;font-family:sans-serif;background:#ddd\">",
        );
        for (name, subject, text) in &letters {
            let page = super::html(subject, text).replace("cid:logo", "logo.png");
            std::fs::write(dir.join(format!("{name}.html")), &page).unwrap();
            index.push_str(&format!("<h3 style=\"margin:24px 24px 8px\">{name}</h3><iframe src=\"{name}.html\" style=\"width:100%;height:640px;border:0\"></iframe>"));
        }
        std::fs::write(dir.join("index.html"), index).unwrap();
    }
}
