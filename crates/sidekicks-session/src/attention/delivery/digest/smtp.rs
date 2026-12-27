//! TLS is established before any credentials leave the service. A server's reply text and
//! transport errors can contain credentials, so only the stage and status survive a failure.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use hyper_util::client::legacy::connect::HttpConnector;
use lettre::message::{Body, Mailbox, header::ContentType};
use lettre::transport::smtp::Error;
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{AsyncSmtpConnection, AsyncTokioStream, TlsParameters};
use lettre::transport::smtp::commands::{Data, Mail, Rcpt};
use lettre::transport::smtp::extension::ClientId;
use lettre::transport::smtp::response::Response;
use lettre::{Address, Message};
use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_contracts::attention::AttentionDeliveryRefusalStage as Stage;
use sidekicks_std::random_hex::random_hex;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::ServerName;
use tower_service::Service as _;

use super::mail_server::MailServer;
use super::{DigestError, MailMessage, MailResult, Stamp};

// Bound each setup exchange separately. A desktop mail client cannot spend the RFC's full
// five minutes apiece waiting for a greeting and for each address.
const COMMAND: Duration = Duration::from_secs(100);
const BODY: Duration = Duration::from_mins(3);
const FINAL_REPLY: Duration = Duration::from_mins(10);

#[derive(Debug)]
struct Encrypted(TlsStream<TcpStream>);

/// Send one message over TLS and commit its claim before the first body byte.
pub(super) async fn send(
    server: &MailServer<'_>,
    password: SecretString,
    message: &MailMessage,
    stamp: &mut Stamp,
) -> Result<MailResult, DigestError> {
    let Ok(address) = server.send_to.parse::<Address>() else {
        return Ok(MailResult::Refused(Stage::Address, None));
    };
    let id = format!("<{}@{}>", random_hex(16)?, address.domain());
    let Ok(mail) = Message::builder()
        .from(Mailbox::new(Some("Sidekicks".to_owned()), address.clone()))
        .to(Mailbox::new(None, address.clone()))
        .message_id(Some(id))
        .subject(&message.subject)
        .header(ContentType::TEXT_PLAIN)
        .body(Body::new(message.body.clone()))
    else {
        return Ok(MailResult::Refused(Stage::Message, None));
    };
    let mut connection = match connect(server).await {
        Ok(connection) => connection,
        Err(result) => return Ok(result),
    };
    if let Err(result) = envelope(&mut connection, server, password, address).await {
        if timeout(COMMAND, connection.abort()).await.is_err() {
            tracing::debug!("the rejected SMTP conversation did not close in time");
        }
        return Ok(result);
    }
    let bytes = mail.formatted();
    stamp.commit().await?;
    let result = submit(&mut connection, &bytes, stamp).await;
    if matches!(result, MailResult::Delivered)
        && !matches!(timeout(COMMAND, connection.quit()).await, Ok(Ok(_)))
    {
        tracing::debug!("the mail server closed after accepting a message");
    }
    Ok(result)
}

async fn connect(server: &MailServer<'_>) -> Result<AsyncSmtpConnection, MailResult> {
    // Stripping brackets from a DNS name could change the mail service chosen in Settings.
    let host = server
        .host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .filter(|host| host.parse::<IpAddr>().is_ok())
        .unwrap_or(server.host);
    let name =
        ServerName::try_from(host.to_owned()).map_err(|_invalid| MailResult::NotEncrypted(None))?;
    let authority = match host.parse::<std::net::Ipv6Addr>() {
        Ok(ip) => format!("[{ip}]:{}", server.port),
        Err(_) => format!("{host}:{}", server.port),
    };
    let destination = http::Uri::builder()
        .scheme("smtp")
        .authority(authority)
        .path_and_query("/")
        .build()
        .map_err(|_invalid| MailResult::NotEncrypted(None))?;
    let mut connector = HttpConnector::new();
    connector.enforce_http(false);
    connector.set_connect_timeout(Some(COMMAND));
    connector.set_nodelay(true);
    let stream = timeout(COMMAND, connector.call(destination))
        .await
        .map_err(|_elapsed| MailResult::TimedOut)?
        .map_err(|_connect| MailResult::Unreachable)?
        .into_inner();
    let hello = match stream
        .local_addr()
        .map_err(|_local| MailResult::Unreachable)?
        .ip()
    {
        IpAddr::V4(ip) => ClientId::Ipv4(ip),
        IpAddr::V6(ip) => ClientId::Ipv6(ip),
    };
    let stream: Box<dyn AsyncTokioStream> = if server.port == 465 {
        let tls = sidekicks_std::tls::connector()
            .await
            .map_err(|_config| MailResult::NotEncrypted(None))?;
        let encrypted = timeout(COMMAND, tls.connect(name, stream))
            .await
            .map_err(|_elapsed| MailResult::TimedOut)?
            .map_err(|_tls| MailResult::NotEncrypted(None))?;
        Box::new(Encrypted(encrypted))
    } else {
        Box::new(stream)
    };
    let mut connection =
        exchange(AsyncSmtpConnection::connect_with_transport(stream, &hello)).await?;
    if server.port != 465 {
        if !connection.can_starttls() {
            return Err(MailResult::NotEncrypted(None));
        }
        let tls = TlsParameters::new_rustls(host.to_owned())
            .map_err(|_config| MailResult::NotEncrypted(None))?;
        match timeout(COMMAND, connection.starttls(tls, &hello)).await {
            Ok(Ok(())) if connection.is_encrypted() => {}
            Ok(Err(error)) if connection.is_encrypted() => {
                return Err(failure(&error, Stage::Address));
            }
            Ok(Err(error)) => return Err(MailResult::NotEncrypted(error.status())),
            Err(_elapsed) => return Err(MailResult::TimedOut),
            Ok(Ok(())) => return Err(MailResult::NotEncrypted(None)),
        }
    }
    Ok(connection)
}

async fn envelope(
    connection: &mut AsyncSmtpConnection,
    server: &MailServer<'_>,
    password: SecretString,
    address: Address,
) -> Result<(), MailResult> {
    let mechanisms = if server.login_first {
        [Mechanism::Login, Mechanism::Plain]
    } else {
        [Mechanism::Plain, Mechanism::Login]
    };
    if connection
        .server_info()
        .get_auth_mechanism(&mechanisms)
        .is_none()
    {
        return Err(MailResult::SignInRefused(None));
    }
    let credentials = Credentials::new(
        server.user_name.to_owned(),
        password.expose_secret().to_owned(),
    );
    match timeout(COMMAND, connection.auth(&mechanisms, &credentials)).await {
        Ok(Ok(reply)) if reply.has_code(235) => {}
        Ok(Ok(reply)) => return Err(MailResult::SignInRefused(Some(reply.code()))),
        Ok(Err(error)) if error.is_permanent() => {
            return Err(MailResult::SignInRefused(error.status()));
        }
        Ok(Err(error)) => return Err(failure(&error, Stage::Address)),
        Err(_elapsed) => return Err(MailResult::TimedOut),
    }
    let sender = exchange(connection.command(Mail::new(Some(address.clone()), vec![]))).await?;
    if !sender.has_code(250) {
        return Err(MailResult::Refused(Stage::Address, Some(sender.code())));
    }
    let recipient = exchange(connection.command(Rcpt::new(address, vec![]))).await?;
    if !(recipient.has_code(250) || recipient.has_code(251) || recipient.has_code(252)) {
        return Err(MailResult::Refused(Stage::Address, Some(recipient.code())));
    }
    let data = exchange(connection.command(Data)).await?;
    if !data.has_code(354) {
        return Err(MailResult::Refused(Stage::Address, Some(data.code())));
    }
    Ok(())
}

async fn exchange<T>(command: impl Future<Output = Result<T, Error>>) -> Result<T, MailResult> {
    timeout(COMMAND, command)
        .await
        .map_err(|_elapsed| MailResult::TimedOut)?
        .map_err(|error| failure(&error, Stage::Address))
}

// Lettre asks the iterator for its end after flushing the last body chunk, immediately before
// sending the final dot. From then on a lost answer could mean the message was accepted.
async fn submit(connection: &mut AsyncSmtpConnection, body: &[u8], stamp: &Stamp) -> MailResult {
    let flushed = Notify::new();
    let parts = body.chunks(16 * 1024).chain(std::iter::from_fn(|| {
        stamp.retain();
        flushed.notify_one();
        None
    }));
    let response = connection.message_iter(parts);
    tokio::pin!(response);
    let reply = tokio::select! {
        reply = &mut response => reply,
        () = flushed.notified() => match timeout(FINAL_REPLY, response).await {
            Ok(reply) => reply,
            Err(_elapsed) => return MailResult::TimedOut,
        },
        () = tokio::time::sleep(BODY) => return MailResult::TimedOut,
    };
    finish(reply, stamp)
}

fn finish(reply: Result<Response, Error>, stamp: &Stamp) -> MailResult {
    match reply {
        Ok(reply) if reply.has_code(250) => MailResult::Delivered,
        Ok(reply) => {
            stamp.release();
            MailResult::Refused(Stage::Message, Some(reply.code()))
        }
        Err(error) => {
            if error.status().is_some() {
                stamp.release();
            }
            failure(&error, Stage::Message)
        }
    }
}

fn failure(error: &Error, stage: Stage) -> MailResult {
    if let Some(status) = error.status() {
        MailResult::Refused(stage, Some(status))
    } else if error.is_timeout() {
        MailResult::TimedOut
    } else {
        MailResult::Unreachable
    }
}

impl AsyncTokioStream for Encrypted {
    fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.0.get_ref().0.peer_addr()
    }
}

impl AsyncRead for Encrypted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for Encrypted {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}
