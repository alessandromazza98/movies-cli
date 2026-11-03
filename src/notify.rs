//! Wake-up emails to Instinct. The email is a hint, not a source of truth:
//! it tells Instinct to confirm with the `status` action. Bodies contain only
//! sanitized TMDB metadata and codes, never tracker text or file paths.
use crate::{
    config::Notify,
    db::Job,
    error::{Error, Result},
};
use lettre::{Message, SmtpTransport, transport::smtp::authentication::Credentials};
use std::time::Duration;

pub fn transport(n: &Notify) -> Result<SmtpTransport> {
    let b = match n.smtp.tls.as_str() {
        "tls" => SmtpTransport::relay(&n.smtp.host),
        "starttls" => SmtpTransport::starttls_relay(&n.smtp.host),
        _ => return Err(Error::invalid("SMTP TLS is required")),
    }
    .map_err(|_| Error::invalid("Invalid SMTP host"))?
    .port(n.smtp.port)
    .timeout(Some(Duration::from_secs(30)));
    let b = if n.smtp.username.is_empty() {
        b
    } else {
        b.credentials(Credentials::new(n.smtp.username.clone(), n.smtp.password.clone()))
    };
    Ok(b.build())
}

fn clean(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric() || " .,:;'!?&()-".contains(*c))
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn message(n: &Notify, outbox_id: i64, job: &Job, state: &str) -> Result<Message> {
    let title = match job.year {
        Some(y) => format!("{} ({y})", clean(&job.title, 100)),
        None => clean(&job.title, 100),
    };
    let seasons = if job.seasons.is_empty() {
        "-".to_string()
    } else {
        job.seasons.iter().map(u16::to_string).collect::<Vec<_>>().join(",")
    };
    let code = job.error.as_ref().and_then(|e| e["code"].as_str()).map_or("-".into(), |s| clean(s, 60));
    let body = format!(
        "movies-cli job update\n\njob_id: {id}\nstate: {state}\nkind: {kind}\ntitle: {title}\ntitle_id: {tid}\nseasons: {seasons}\nerror_code: {code}\n\n\
         This message only signals a change. Confirm with the movies API action \"status\" and job_id {id} before telling the user.\n",
        id = job.id,
        kind = if job.kind == crate::tmdb::Kind::Tv { "tv" } else { "movie" },
        tid = clean(&job.title_id, 40),
    );
    Message::builder()
        .from(n.smtp.from.parse().map_err(|_| Error::invalid("Invalid sender"))?)
        .to(n.to.parse().map_err(|_| Error::invalid("Invalid notification recipient"))?)
        .message_id(Some(format!("<{}.{outbox_id}@movies-cli.local>", job.id)))
        .subject(format!("[movies-cli] {state} {}", job.id))
        .body(body)
        .map_err(|_| Error::internal("Cannot construct notification email"))
}
