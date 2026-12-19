// SPDX-License-Identifier: GPL-3.0-or-later
//! The HTML part of the hub's e-mails, made from their text part so the two never say different things.
//!
//! A text is paragraphs split by a blank line. A paragraph that is one word is the code (a big box), or a link when
//! it is an `ondaero://` or `https://` address (a button, the address under it); a link may also end a paragraph.
//! Lines "1. …" make a numbered list. The closing "If …" paragraph is the quiet note. Everything is escaped: a hub's
//! or a person's name is shown, never read as HTML. The logo is the message's inline image `cid:logo`.
//!
//! The words of each e-mail, in English and Russian, are here too: a person's e-mails are in the language their
//! app asked in (`lang`, kept with the account), English when it never said.

/// The logo the HTML shows: an inline image of the message, `Content-ID: <logo>`.
pub const LOGO: &[u8] = include_bytes!("mail-logo.png");

/// The language of a person's e-mails.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Lang {
    #[default]
    En,
    Ru,
}

impl Lang {
    /// A language tag (`ru`, `ru-RU`, `en-GB`; or an `Accept-Language` value, its first tag): Russian or English,
    /// `None` for anything else.
    pub fn parse(tag: &str) -> Option<Lang> {
        let first = tag.split([',', ';']).next()?.trim().to_ascii_lowercase();
        let primary = first.split(['-', '_']).next()?;
        match primary {
            "ru" => Some(Lang::Ru),
            "en" => Some(Lang::En),
            _ => None,
        }
    }

    /// As kept with the account: `en` or `ru`.
    pub fn code(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Ru => "ru",
        }
    }

    /// The language a text is written in: Russian if it has Cyrillic letters.
    fn of_text(text: &str) -> Lang {
        if text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)) {
            Lang::Ru
        } else {
            Lang::En
        }
    }
}

/// An e-mail's subject and text.
pub struct Letter {
    pub subject: String,
    pub text: String,
}

fn letter(subject: impl Into<String>, text: impl Into<String>) -> Letter {
    Letter {
        subject: subject.into(),
        text: text.into(),
    }
}

/// A cloud account's sign-in code (the address has an account).
pub fn sign_in(lang: Lang, code: &str) -> Letter {
    match lang {
        Lang::En => letter(
            "Your Ondaero sign-in code",
            format!(
                "Your code for signing in to Ondaero:\n\n{code}\n\n\
                 Enter it in the Ondaero app. It works once, for 10 minutes.\n\n\
                 If you did not ask for it, ignore this e-mail: nobody can sign in without the code.\n"
            ),
        ),
        Lang::Ru => letter(
            "Код для входа в Ondaero",
            format!(
                "Ваш код для входа в Ondaero:\n\n{code}\n\n\
                 Введите его в приложении Ondaero. Он действует один раз, 10 минут.\n\n\
                 Если вы его не запрашивали, просто не обращайте внимания на это письмо: без кода войти нельзя.\n"
            ),
        ),
    }
}

/// A cloud hub's code for making an account (the address has none yet).
pub fn sign_up(lang: Lang, code: &str) -> Letter {
    match lang {
        Lang::En => letter(
            "Create your Ondaero account",
            format!(
                "Your code for creating your Ondaero account:\n\n{code}\n\n\
                 Enter it in the Ondaero app. It works once, for 10 minutes.\n\n\
                 If you did not ask for it, ignore this e-mail: no account is made without the code.\n"
            ),
        ),
        Lang::Ru => letter(
            "Создание аккаунта Ondaero",
            format!(
                "Ваш код для создания аккаунта Ondaero:\n\n{code}\n\n\
                 Введите его в приложении Ondaero. Он действует один раз, 10 минут.\n\n\
                 Если вы его не запрашивали, просто не обращайте внимания на это письмо: без кода аккаунт не \
                 создаётся.\n"
            ),
        ),
    }
}

/// A self-hosted hub's sign-in code, `shown` as `ABCD-EFGH`.
pub fn hub_sign_in(lang: Lang, hub: &str, shown: &str) -> Letter {
    match lang {
        Lang::En => letter(
            "Your Ondaero sign-in code",
            format!(
                "Your code for signing in to the Ondaero hub \"{hub}\":\n\n{shown}\n\n\
                 In the Ondaero app choose Join a hub, then Code by e-mail, and enter it. It works once, for 15 \
                 minutes.\n\n\
                 If you did not ask for it, ignore this e-mail: nobody can sign in without the code.\n"
            ),
        ),
        Lang::Ru => letter(
            "Код для входа в Ondaero",
            format!(
                "Ваш код для входа в хаб Ondaero «{hub}»:\n\n{shown}\n\n\
                 В приложении Ondaero выберите «Подключиться к хабу», затем «Код по почте», и введите его. Он \
                 действует один раз, 15 минут.\n\n\
                 Если вы его не запрашивали, просто не обращайте внимания на это письмо: без кода войти нельзя.\n"
            ),
        ),
    }
}

/// A cloud account's notice of a new sign-in: `what` is the device's kind and system (`phone, Android 15`).
pub fn signed_in(lang: Lang, what: &str) -> Letter {
    match lang {
        Lang::En => letter(
            "New sign-in to your Ondaero account",
            format!(
                "A device signed in to your Ondaero account: {what}.\n\n\
                 If it was you, there is nothing to do. If not, remove it in Settings, Devices, on one of your \
                 devices.\n"
            ),
        ),
        Lang::Ru => letter(
            "Новый вход в аккаунт Ondaero",
            format!(
                "В ваш аккаунт Ondaero вошло устройство: {what}.\n\n\
                 Если это были вы, ничего делать не нужно. Если нет, удалите его в «Настройки → Устройства» на \
                 любом из ваших устройств.\n"
            ),
        ),
    }
}

/// The code that makes a new address the account's e-mail.
pub fn email_change(lang: Lang, code: &str) -> Letter {
    match lang {
        Lang::En => letter(
            "Confirm your new Ondaero e-mail",
            format!(
                "Your code for making this the e-mail of your Ondaero account:\n\n{code}\n\n\
                 Enter it in the Ondaero app, in your profile. It works once, for 10 minutes.\n\n\
                 If you did not ask for it, ignore this e-mail: nothing changes without the code.\n"
            ),
        ),
        Lang::Ru => letter(
            "Подтвердите новую почту Ondaero",
            format!(
                "Ваш код, чтобы сделать этот адрес почтой аккаунта Ondaero:\n\n{code}\n\n\
                 Введите его в приложении Ondaero, в профиле. Он действует один раз, 10 минут.\n\n\
                 Если вы его не запрашивали, просто не обращайте внимания на это письмо: без кода ничего не \
                 изменится.\n"
            ),
        ),
    }
}

/// To the address an account's e-mail was changed from: `link` takes the account back.
pub fn email_changed(lang: Lang, link: &str) -> Letter {
    match lang {
        Lang::En => letter(
            "Your Ondaero e-mail was changed",
            format!(
                "The e-mail of your Ondaero account is no longer this address.\n\n\
                 If it was you, there is nothing to do. If not, take the account back within 7 days:\n\n{link}\n\n\
                 This address becomes the account's e-mail again, and every device and connected app is signed out. \
                 Then sign in with a code sent here.\n"
            ),
        ),
        Lang::Ru => letter(
            "Почта аккаунта Ondaero изменена",
            format!(
                "Этот адрес больше не почта вашего аккаунта Ondaero.\n\n\
                 Если это сделали вы, ничего делать не нужно. Если нет, верните аккаунт в течение 7 дней:\n\n{link}\n\n\
                 Этот адрес снова станет почтой аккаунта, а все устройства и подключённые приложения выйдут из него. \
                 После этого войдите с кодом, который придёт сюда.\n"
            ),
        ),
    }
}

/// The code that deletes the account.
pub fn delete(lang: Lang, code: &str) -> Letter {
    match lang {
        Lang::En => letter(
            "Delete your Ondaero account",
            format!(
                "Your code for deleting your Ondaero account:\n\n{code}\n\n\
                 Entering it deletes the account, its devices and everything only it has. It works once, for 10 \
                 minutes.\n\n\
                 If you did not ask for it, someone has one of your devices: remove it in Settings and keep this \
                 code to yourself.\n"
            ),
        ),
        Lang::Ru => letter(
            "Удаление аккаунта Ondaero",
            format!(
                "Ваш код для удаления аккаунта Ondaero:\n\n{code}\n\n\
                 Если его ввести, аккаунт, его устройства и всё, что есть только у него, будут удалены. Он действует \
                 один раз, 10 минут.\n\n\
                 Если вы его не запрашивали, кто-то пользуется одним из ваших устройств: удалите его в настройках и \
                 никому не сообщайте этот код.\n"
            ),
        ),
    }
}

/// A new person's invitation to a hub, from `inviter`: the code `shown` and the link that holds it.
pub fn person_invite(lang: Lang, inviter: &str, hub: &str, shown: &str, link: &str) -> Letter {
    match lang {
        Lang::En => {
            let inviter = if inviter.is_empty() { "Someone" } else { inviter };
            letter(
                format!("{inviter} invited you to Ondaero"),
                format!(
                    "{inviter} invited you to Ondaero, on the hub \"{hub}\".\n\n\
                     1. Install Ondaero on your computer or phone.\n\
                     2. Choose Join a hub, then I was invited.\n\
                     3. Enter this code: {shown}\n\n\
                     Or open this link on that device:\n{link}\n\n\
                     The code works once, for 7 days. If you did not expect this, ignore this e-mail.\n"
                ),
            )
        }
        Lang::Ru => {
            let inviter = if inviter.is_empty() { "Вас" } else { inviter };
            let subject = if inviter == "Вас" {
                "Вас пригласили в Ondaero".to_string()
            } else {
                format!("{inviter} приглашает вас в Ondaero")
            };
            letter(
                subject.clone(),
                format!(
                    "{subject}, в хаб «{hub}».\n\n\
                     1. Установите Ondaero на компьютер или телефон.\n\
                     2. Выберите «Подключиться к хабу», затем «Меня пригласили».\n\
                     3. Введите этот код: {shown}\n\n\
                     Или откройте эту ссылку на том устройстве:\n{link}\n\n\
                     Код действует один раз, 7 дней. Если вы не ждали приглашения, просто не обращайте внимания на \
                     это письмо.\n"
                ),
            )
        }
    }
}

/// An invitation into a space or a list: the link that joins at once (a cloud hub's), and the code for typing.
pub fn workspace_invite(invite: &crate::tasks::InviteMail) -> Letter {
    let code = invite.code;
    match invite.lang {
        Lang::En => {
            let inviter = if invite.inviter.is_empty() {
                "Someone"
            } else {
                invite.inviter
            };
            let what = match (invite.list, invite.place) {
                (true, "") => "a list".to_string(),
                (false, "") => "a shared space".to_string(),
                (true, place) => format!("the list \"{place}\""),
                (false, place) => format!("the space \"{place}\""),
            };
            let how = match invite.link {
                Some(link) => format!(
                    "Press the button to join. If you have no account yet, it is made for this address.\n{link}\n\n\
                     Or enter this code in Ondaero, under Enter invitation code:\n\n{code}\n\n\
                     The link and the code work once, for 7 days."
                ),
                None => format!(
                    "Open Team in your Ondaero app and enter this code:\n\n{code}\n\nIt works once, for 7 days."
                ),
            };
            letter(
                format!("{inviter} invited you to {what} in Ondaero"),
                format!(
                    "{inviter} invited you to {what} in Ondaero.\n\n{how} Do not forward this e-mail: it is only for \
                     you.\n\nIf you did not expect it, ignore this e-mail.\n"
                ),
            )
        }
        Lang::Ru => {
            let what = match (invite.list, invite.place) {
                (true, "") => "в список".to_string(),
                (false, "") => "в общее пространство".to_string(),
                (true, place) => format!("в список «{place}»"),
                (false, place) => format!("в пространство «{place}»"),
            };
            let lead = if invite.inviter.is_empty() {
                format!("Вас приглашают {what} в Ondaero")
            } else {
                format!("{} приглашает вас {what} в Ondaero", invite.inviter)
            };
            let how = match invite.link {
                Some(link) => format!(
                    "Нажмите кнопку, чтобы присоединиться. Если аккаунта ещё нет, он создастся на этот адрес.\n{link}\n\n\
                     Или введите этот код в Ondaero, в разделе «Ввести код приглашения»:\n\n{code}\n\n\
                     Ссылка и код действуют один раз, 7 дней."
                ),
                None => format!(
                    "Откройте «Команда» в своём приложении Ondaero и введите этот код:\n\n{code}\n\n\
                     Он действует один раз, 7 дней."
                ),
            };
            letter(
                lead.clone(),
                format!(
                    "{lead}.\n\n{how} Не пересылайте это письмо: оно только для вас.\n\n\
                     Если вы не ждали приглашения, просто не обращайте внимания на это письмо.\n"
                ),
            )
        }
    }
}

/// `subject` and `text` as an e-mail's HTML, its own words in the text's language.
pub fn html(subject: &str, text: &str) -> String {
    let lang = Lang::of_text(&format!("{subject}{text}"));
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
        body.push_str(&block(paragraph, last, lang));
    }
    format!(
        r#"<!DOCTYPE html>
<html lang="{lang}">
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
{footer}
</td></tr>
</table>
</td></tr>
</table>
</body>
</html>
"#,
        title = escape(subject),
        preheader = escape(&preheader),
        lang = lang.code(),
        footer = match lang {
            Lang::En =>
                "Ondaero — your tasks and notes on every device.<br>Nobody from Ondaero will ever ask you for a code.",
            Lang::Ru =>
                "Ondaero — ваши задачи и заметки на всех устройствах.<br>Сотрудники Ondaero никогда не просят сообщить код.",
        },
    )
}

const TEXT: &str =
    "margin:0 0 16px 0;font:15px/1.6 -apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;color:#111318;";
const NOTE: &str = "margin:8px 0 0 0;padding-top:16px;border-top:1px solid #eceef1;font:13px/1.55 -apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;color:#6b7280;";

/// One paragraph of the text as HTML; `last`: the closing one.
fn block(paragraph: &str, last: bool, lang: Lang) -> String {
    let lines: Vec<&str> = paragraph.lines().map(str::trim).collect();
    if let [only] = lines.as_slice() {
        if is_link(only) {
            return button(only, lang);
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
        return format!("{}{}", text(&first.join("\n"), false), button(link, lang));
    }
    text(
        paragraph,
        last && (paragraph.starts_with("If ") || paragraph.starts_with("Если ")),
    )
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

fn button(link: &str, lang: Lang) -> String {
    let link = escape(link);
    let open = match lang {
        Lang::En => "Open in Ondaero",
        Lang::Ru => "Открыть в Ondaero",
    };
    format!(
        r#"<table role="presentation" cellpadding="0" cellspacing="0" style="margin:4px 0 8px 0;"><tr><td class="button" style="border-radius:10px;background:#111318;">
<a href="{link}" class="button" style="display:inline-block;padding:12px 22px;font:600 15px/1 -apple-system,'Segoe UI',Roboto,Helvetica,Arial,sans-serif;color:#ffffff;text-decoration:none;border-radius:10px;background:#111318;">{open}</a>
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
    fn a_russian_e_mail_has_russian_around_it_too() {
        let mail = person_invite(Lang::Ru, "Анна", "Студия", "ABCD-EFGH-JKLM", "ondaero://join?c=X");
        assert_eq!(mail.subject, "Анна приглашает вас в Ondaero");
        let page = html(&mail.subject, &mail.text);
        assert!(page.contains(r#"<html lang="ru">"#));
        assert!(page.contains(">Открыть в Ondaero</a>"));
        assert!(page.contains("Сотрудники Ondaero никогда не просят сообщить код."));
        assert!(page.contains(">ABCD-EFGH-JKLM</b>"));
        let page = html(&sign_in(Lang::Ru, "482913").subject, &sign_in(Lang::Ru, "482913").text);
        assert!(page.contains(r#"<p class="soft rule""#));
        assert!(page.contains(">482913</div>"));
        assert_eq!(Lang::parse("ru-RU,ru;q=0.9,en;q=0.8"), Some(Lang::Ru));
        assert_eq!(Lang::parse("uk"), None);
        assert_eq!(
            person_invite(Lang::Ru, "", "Студия", "X", "ondaero://x").subject,
            "Вас пригласили в Ondaero"
        );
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

/// `cargo test -- --ignored write_previews`: every e-mail the hub sends, in English and Russian, as HTML files in
/// target/mail-previews (index.html shows them all).
#[cfg(test)]
mod previews {
    use super::*;

    #[test]
    #[ignore = "writes files to look at"]
    fn write_previews() {
        let link = "ondaero://join?v=2&h=studio.local&c=ABCDEFGHJKLM";
        let web = "https://app.ondaero.com/join#ABCDEFGHJKLMNPQR";
        let invited = |lang, link, list| crate::tasks::InviteMail {
            code: "ABCD-EFGH-JKLM-NPQR",
            link,
            inviter: "Anna",
            place: if list { "Launch" } else { "Studio" },
            list,
            lang,
        };
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/mail-previews");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("logo.png"), LOGO).unwrap();
        let mut index = String::from(
            "<!DOCTYPE html><meta charset=utf-8><title>Ondaero e-mails</title>\
             <body style=\"margin:0;font-family:sans-serif;background:#ddd\">",
        );
        for lang in [Lang::En, Lang::Ru] {
            let letters = [
                ("sign-in", sign_in(lang, "482913")),
                ("sign-up", sign_up(lang, "207561")),
                ("hub-sign-in", hub_sign_in(lang, "Home", "K7QM-ZP3X")),
                ("new-sign-in", signed_in(lang, "phone, Android 15")),
                ("change-email", email_change(lang, "639204")),
                (
                    "email-changed",
                    email_changed(lang, "https://hub.example.test/v1/email-undo?t=p.s"),
                ),
                ("delete", delete(lang, "815370")),
                ("invite", person_invite(lang, "Anna", "Studio", "ABCD-EFGH-JKLM", link)),
                ("workspace", workspace_invite(&invited(lang, None, false))),
                ("workspace-link", workspace_invite(&invited(lang, Some(web), false))),
                ("list-link", workspace_invite(&invited(lang, Some(web), true))),
            ];
            for (name, mail) in letters {
                let file = format!("{name}-{}.html", lang.code());
                let page = html(&mail.subject, &mail.text).replace("cid:logo", "logo.png");
                std::fs::write(dir.join(&file), &page).unwrap();
                index.push_str(&format!(
                    "<h3 style=\"margin:24px 24px 8px\">{file}</h3>\
                     <iframe src=\"{file}\" style=\"width:100%;height:640px;border:0\"></iframe>"
                ));
            }
        }
        std::fs::write(dir.join("index.html"), index).unwrap();
    }
}
