//! Sends one e-mail with attachments over the operator's SMTP server (DAF Phase 15).
//!
//! Written out, as the Engine builds without a mail crate. It says exactly how far it came,
//! because an e-mail cannot be taken back: until the final dot is sent nothing was delivered and
//! the try may be repeated; after it only the server's answer counts, and without one nobody knows
//! (`Outcome::Uncertain`, never sent again by the system).
//!
//! The connection is always encrypted and the server's certificate checked; only a server on this
//! machine may be used without (`none`).

use std::sync::Arc;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

/// How a try to deliver something ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Accepted, with the proof.
    Sent(serde_json::Value),
    /// It certainly did not arrive; it may be tried again.
    NotSent(String),
    /// It did not arrive and never will as it is.
    Refused(String),
    /// Sent, and nobody knows whether it arrived.
    Uncertain(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    Tls,
    StartTls,
    None,
}

#[derive(Clone)]
pub struct MailSettings {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub login: Option<(String, String)>,
    pub from: String,
    pub tls: Arc<rustls::ClientConfig>,
}

impl std::fmt::Debug for MailSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MailSettings")
            .field("host", &self.host)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

pub struct Attachment<'a> {
    /// Already safe (`task::files::safe_name`).
    pub name: String,
    pub data: &'a [u8],
}

pub struct Mail<'a> {
    pub to: &'a str,
    pub subject: &'a str,
    pub text: &'a str,
    pub attachments: &'a [Attachment<'a>],
    /// The part of the Message-ID before the `@`: the same for every try of one delivery.
    pub id: &'a str,
}

const STEP: Duration = Duration::from_secs(30);
/// For the whole message, and for the answer to it: a server may look into every file first. A
/// delivery's own budget ends what takes longer than that in all.
const MESSAGE: Duration = Duration::from_secs(240);

/// An address this system can write to: plain ASCII, one `@`, a real-looking domain. Nothing in
/// it can end a line or add a recipient.
pub fn check_address(address: &str) -> Result<String, &'static str> {
    const WRONG: &str = "is not an e-mail address this system can send to";
    let address = address.trim();
    let (local, domain) = address.rsplit_once('@').ok_or(WRONG)?;
    let local_ok = !local.is_empty()
        && local.len() <= 64
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+/=?^_`{|}~-.".contains(&b));
    let labels: Vec<&str> = domain.split('.').collect();
    let domain_ok = labels.len() >= 2
        && labels.iter().all(|l| {
            !l.is_empty()
                && l.len() <= 63
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    if local_ok && domain_ok && address.len() <= 254 {
        Ok(address.to_ascii_lowercase())
    } else {
        Err(WRONG)
    }
}

fn wrapped(data: &[u8]) -> String {
    let text = B64.encode(data);
    let mut out = String::with_capacity(text.len() + text.len() / 38 + 2);
    for line in text.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(line).unwrap_or_default());
        out.push_str("\r\n");
    }
    out
}

/// A header's text: as it is when plain, else as encoded words (RFC 2047) on folded lines.
fn header_text(text: &str) -> String {
    let clean: String = text
        .chars()
        .map(|c| {
            if crate::text::unsafe_to_show(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    if clean.is_ascii() && clean.len() <= 60 && !clean.contains("=?") {
        return clean;
    }
    let mut words: Vec<String> = Vec::new();
    let mut part = String::new();
    for c in clean.chars() {
        if part.len() + c.len_utf8() > 42 {
            words.push(std::mem::take(&mut part));
        }
        part.push(c);
    }
    words.push(part);
    words
        .iter()
        .map(|w| format!("=?UTF-8?B?{}?=", B64.encode(w)))
        .collect::<Vec<_>>()
        .join("\r\n ")
}

fn percent(name: &str) -> String {
    name.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"._-".contains(&b) {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// `filename` for every reader, and the exact name for those that know RFC 2231. Also used for
/// downloads.
pub fn disposition(name: &str) -> String {
    let plain: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || " ._-()".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!(
        "attachment; filename=\"{plain}\"; filename*=UTF-8''{}",
        percent(name)
    )
}

fn message_id(settings: &MailSettings, mail: &Mail<'_>) -> String {
    let domain = settings.from.rsplit('@').next().unwrap_or("localhost");
    format!("<{}@{domain}>", mail.id)
}

/// The whole message. Every body is base64, so no line of it can end the message early.
fn compose(settings: &MailSettings, mail: &Mail<'_>) -> String {
    let now = time::OffsetDateTime::now_utc();
    let date = now
        .format(&time::format_description::well_known::Rfc2822)
        .unwrap_or_default();
    let boundary = format!("=_{}", mail.id);
    let mut out = format!(
        "From: <{}>\r\nTo: <{}>\r\nSubject: {}\r\nDate: {date}\r\nMessage-ID: {}\r\n\
         MIME-Version: 1.0\r\nAuto-Submitted: auto-generated\r\n\
         Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n\
         --{boundary}\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}",
        settings.from,
        mail.to,
        header_text(mail.subject),
        message_id(settings, mail),
        wrapped(mail.text.as_bytes()),
    );
    for file in mail.attachments {
        out.push_str(&format!(
            "--{boundary}\r\nContent-Type: application/octet-stream\r\n\
             Content-Disposition: {}\r\nContent-Transfer-Encoding: base64\r\n\r\n{}",
            disposition(&file.name).replace("; ", ";\r\n "),
            wrapped(file.data),
        ));
    }
    out.push_str(&format!("--{boundary}--\r\n"));
    out
}

trait Wire: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Wire for T {}

struct Smtp {
    wire: BufReader<Box<dyn Wire>>,
}

struct Reply {
    code: u16,
    text: String,
}

impl Smtp {
    /// The server's answer: its code and lines (at most 100 lines of 2000 characters).
    async fn reply(&mut self) -> Result<Reply, String> {
        self.reply_within(STEP).await
    }

    async fn reply_within(&mut self, limit: Duration) -> Result<Reply, String> {
        let read = async {
            let mut text = String::new();
            for _ in 0..100 {
                let mut line = Vec::new();
                let n = (&mut self.wire)
                    .take(2000)
                    .read_until(b'\n', &mut line)
                    .await
                    .map_err(|_| "the mail server ended the connection".to_string())?;
                if n == 0 {
                    return Err("the mail server ended the connection".to_string());
                }
                let line = String::from_utf8_lossy(&line).trim_end().to_string();
                let code = line
                    .get(..3)
                    .and_then(|c| c.parse::<u16>().ok())
                    .ok_or("the mail server answered something that is no SMTP")?;
                text.push_str(line.get(4..).unwrap_or_default());
                text.push('\n');
                if line.as_bytes().get(3) != Some(&b'-') {
                    return Ok(Reply { code, text });
                }
            }
            Err("the mail server's answer does not end".to_string())
        };
        tokio::time::timeout(limit, read)
            .await
            .map_err(|_| "the mail server did not answer in time".to_string())?
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), String> {
        let wire = self.wire.get_mut();
        let send = async {
            wire.write_all(data).await?;
            wire.flush().await
        };
        tokio::time::timeout(MESSAGE, send)
            .await
            .map_err(|_| "the mail server did not take the message in time".to_string())?
            .map_err(|_| "the mail server ended the connection".to_string())
    }

    async fn ask(&mut self, line: &str) -> Result<Reply, String> {
        self.write(format!("{line}\r\n").as_bytes()).await?;
        self.reply().await
    }

    /// Asks, and takes nothing but `code`. The command itself is never in the error.
    async fn expect(&mut self, line: &str, code: u16, what: &str) -> Result<Reply, String> {
        let reply = self.ask(line).await?;
        if reply.code == code {
            Ok(reply)
        } else {
            Err(format!("the mail server answered {} to {what}", reply.code))
        }
    }
}

async fn encrypt(settings: &MailSettings, plain: Box<dyn Wire>) -> Result<Box<dyn Wire>, String> {
    let name = rustls::pki_types::ServerName::try_from(settings.host.clone())
        .map_err(|_| "the mail server's name is not valid".to_string())?;
    let stream = tokio::time::timeout(
        STEP,
        TlsConnector::from(settings.tls.clone()).connect(name, plain),
    )
    .await
    .map_err(|_| "the mail server did not answer in time".to_string())?
    .map_err(|_| {
        "no secure connection to the mail server (is its certificate valid?)".to_string()
    })?;
    Ok(Box::new(stream))
}

/// Connects, says hello, encrypts and signs in.
async fn open(settings: &MailSettings) -> Result<Smtp, String> {
    let tcp = tokio::time::timeout(
        STEP,
        TcpStream::connect((settings.host.as_str(), settings.port)),
    )
    .await
    .map_err(|_| "the mail server could not be reached".to_string())?
    .map_err(|_| "the mail server could not be reached".to_string())?;
    let mut wire: Box<dyn Wire> = Box::new(tcp);
    if settings.security == Security::Tls {
        wire = encrypt(settings, wire).await?;
    }
    let mut smtp = Smtp {
        wire: BufReader::new(wire),
    };
    let hello = smtp.reply().await?;
    if hello.code != 220 {
        return Err(format!(
            "the mail server answered {} to the connection",
            hello.code
        ));
    }
    let domain = settings.from.rsplit('@').next().unwrap_or("localhost");
    let ehlo = format!("EHLO {domain}");
    let mut can = smtp.expect(&ehlo, 250, "EHLO").await?;
    if settings.security == Security::StartTls {
        smtp.expect("STARTTLS", 220, "STARTTLS").await?;
        // What came before the encryption is worth nothing: somebody in between may have added it.
        if !smtp.wire.buffer().is_empty() {
            return Err("the mail server sent more than its answer to STARTTLS".into());
        }
        smtp = Smtp {
            wire: BufReader::new(encrypt(settings, smtp.wire.into_inner()).await?),
        };
        can = smtp.expect(&ehlo, 250, "EHLO").await?;
    }
    if let Some((user, password)) = &settings.login {
        let ways = can
            .text
            .lines()
            .find(|l| l.to_ascii_uppercase().starts_with("AUTH"))
            .unwrap_or_default()
            .to_ascii_uppercase();
        let said = if !ways.contains("PLAIN") && ways.contains("LOGIN") {
            smtp.expect("AUTH LOGIN", 334, "the sign-in").await?;
            smtp.expect(&B64.encode(user), 334, "the sign-in").await?;
            smtp.ask(&B64.encode(password)).await?
        } else {
            smtp.ask(&format!(
                "AUTH PLAIN {}",
                B64.encode(format!("\0{user}\0{password}"))
            ))
            .await?
        };
        if said.code != 235 {
            return Err(format!(
                "the mail server refused the sign-in ({})",
                said.code
            ));
        }
    }
    Ok(smtp)
}

/// Sends the mail; how it ended.
pub async fn send(settings: &MailSettings, mail: &Mail<'_>) -> Outcome {
    let mut smtp = match open(settings).await {
        Ok(smtp) => smtp,
        Err(problem) => return Outcome::NotSent(problem),
    };
    for (line, good, what) in [
        (
            format!("MAIL FROM:<{}>", settings.from),
            &[250][..],
            "the sender",
        ),
        (
            format!("RCPT TO:<{}>", mail.to),
            &[250, 251][..],
            "the recipient",
        ),
        ("DATA".to_string(), &[354][..], "DATA"),
    ] {
        match smtp.ask(&line).await {
            Err(problem) => return Outcome::NotSent(problem),
            Ok(reply) if good.contains(&reply.code) => {}
            Ok(reply) => {
                let problem = format!("the mail server answered {} to {what}", reply.code);
                return if reply.code >= 500 {
                    Outcome::Refused(problem)
                } else {
                    Outcome::NotSent(problem)
                };
            }
        }
    }
    // Every line is made here and none begins with a dot (base64, headers, the boundary).
    let message = compose(settings, mail);
    debug_assert!(!message.lines().any(|l| l.starts_with('.')));
    if let Err(problem) = smtp.write(message.as_bytes()).await {
        return Outcome::NotSent(problem); // the message was never ended
    }
    let end = match smtp.write(b".\r\n").await {
        Ok(()) => smtp.reply_within(MESSAGE).await,
        Err(problem) => Err(problem),
    };
    match end {
        Ok(reply) if reply.code == 250 => {
            let _ = tokio::time::timeout(Duration::from_secs(2), smtp.write(b"QUIT\r\n")).await;
            let said: String = reply.text.trim().chars().take(200).collect();
            Outcome::Sent(serde_json::json!({
                "messageId": message_id(settings, mail),
                "serverReply": format!("250 {}", crate::text::shown(&said)),
            }))
        }
        Ok(reply) if reply.code >= 500 => Outcome::Refused(format!(
            "the mail server refused the message ({})",
            reply.code
        )),
        Ok(reply) if reply.code >= 400 => Outcome::NotSent(format!(
            "the mail server did not take the message ({})",
            reply.code
        )),
        Ok(reply) => Outcome::Uncertain(format!("the mail server answered {}", reply.code)),
        Err(problem) => Outcome::Uncertain(problem),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_addresses_are_written_to() {
        assert_eq!(
            check_address(" Ann.B+x@Example.com ").unwrap(),
            "ann.b+x@example.com"
        );
        for bad in [
            "",
            "ann",
            "ann@",
            "@example.com",
            "ann@localhost",
            "a b@example.com",
            "ann@example.com>\r\nRCPT TO:<x@y.z",
            "ann@exa\nmple.com",
            "ann@example..com",
            "<ann@example.com>",
            "a,b@example.com",
            "änn@example.com",
            "ann@-x.com",
            ".a@example.com",
        ] {
            assert!(check_address(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn headers_hold_one_value_each() {
        assert_eq!(header_text("Report\r\nBcc: x@y.z"), "Report  Bcc: x@y.z");
        let long = header_text(&"Größe ".repeat(30));
        assert!(
            long.split("\r\n ")
                .all(|w| w.len() <= 75 && w.starts_with("=?UTF-8?B?"))
        );
        assert_eq!(
            disposition("Größe 1.csv"),
            "attachment; filename=\"Gr__e 1.csv\"; filename*=UTF-8''Gr%C3%B6%C3%9Fe%201.csv"
        );
    }
}
