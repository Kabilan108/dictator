//! Notices the session locking and the machine going to sleep, so that a
//! recording pauses before anything is typed at a lock screen.
//!
//! logind's `Lock` signal is only a request to lock, and a locker started
//! directly never sends it. The compositor sets `LockedHint` once the screen
//! is locked, whoever locked it, so that decides how long a recording has to
//! stay paused.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use zbus::zvariant::{OwnedObjectPath, OwnedValue};
use zbus::{Connection, MatchRule, MessageStream};

use super::engine::Msg;
use super::gate::Door;

const LOGIN: &str = "org.freedesktop.login1";
const MANAGER_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";
const USER: &str = "org.freedesktop.login1.User";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const LOCKED: &str = "LockedHint";
const ANSWER_LIMIT: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(5);

/// Where to hear about locking and sleep.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Guard {
    #[default]
    SystemBus,
    /// A bus address with a stand-in for logind.
    Bus(String),
    /// Nobody is watching, which tests without a bus ask for.
    Off,
}

/// Reports until `closing` fires, connecting again whenever the bus is lost.
pub(super) async fn watch(guard: Guard, door: Door, closing: CancellationToken) {
    if guard == Guard::Off {
        door.send(Msg::Guarded(Ok(())));
        return;
    }
    let follow = async {
        loop {
            let ended = match follow(&guard, &door).await {
                Ok(()) => "logind went away".to_string(),
                Err(error) => format!("{error:#}"),
            };
            warn!("cannot tell when the session locks: {ended}");
            door.send(Msg::Guarded(Err(ended)));
            tokio::time::sleep(RETRY).await;
        }
    };
    tokio::select! {
        () = closing.cancelled() => {}
        () = follow => {}
    }
}

async fn within<T>(what: &str, answer: impl Future<Output = zbus::Result<T>>) -> Result<T> {
    tokio::time::timeout(ANSWER_LIMIT, answer)
        .await
        .with_context(|| format!("timed out {what}"))?
        .with_context(|| format!("failed {what}"))
}

async fn follow(guard: &Guard, door: &Door) -> Result<()> {
    let connecting = async {
        match guard {
            Guard::Bus(address) => {
                zbus::connection::Builder::address(address.as_str())?
                    .build()
                    .await
            }
            Guard::SystemBus | Guard::Off => Connection::system().await,
        }
    };
    let bus = within("connecting to the system bus", connecting).await?;
    let session = display_session(&bus).await?;

    // Subscribed before the first look, so no change falls between the two.
    let mut sleep = signals(&bus, MANAGER_PATH, MANAGER, "PrepareForSleep").await?;
    let mut lock = signals(&bus, &session, SESSION, "Lock").await?;
    let mut changes = signals(&bus, &session, PROPERTIES, "PropertiesChanged").await?;
    let first = door.arrive(true);
    door.send(Msg::Locked(locked(&bus, &session).await?, first));
    door.send(Msg::Asleep(false, door.arrive(false)));
    door.send(Msg::Guarded(Ok(())));
    debug!("watching the session for locking and sleep");
    loop {
        // The input closes with the signal, before what it says is looked up.
        tokio::select! {
            Some(message) = sleep.next() => match message?.body().deserialize::<bool>() {
                Ok(asleep) => door.send(Msg::Asleep(asleep, door.arrive(asleep))),
                Err(error) => warn!(%error, "ignoring malformed PrepareForSleep signal"),
            },
            Some(message) = lock.next() => {
                message?;
                door.send(Msg::LockRequested(door.arrive(true)));
            }
            Some(message) = changes.next() => {
                if concerns_lock(&message?) {
                    let arrival = door.arrive(true);
                    door.send(Msg::Locked(locked(&bus, &session).await?, arrival));
                }
            }
            else => return Ok(()),
        }
    }
}

/// The user's graphical session. The service itself runs outside of any, in
/// the user manager.
async fn display_session(bus: &Connection) -> Result<String> {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let reply = within(
        "asking logind for the user",
        bus.call_method(Some(LOGIN), MANAGER_PATH, Some(MANAGER), "GetUser", &(uid,)),
    )
    .await?;
    let user: OwnedObjectPath = reply.body().deserialize()?;
    let display = property(bus, user.as_str(), USER, "Display").await?;
    let (id, path): (String, OwnedObjectPath) = display.try_into()?;
    if id.is_empty() {
        bail!("logind knows no graphical session");
    }
    Ok(path.to_string())
}

async fn locked(bus: &Connection, session: &str) -> Result<bool> {
    Ok(property(bus, session, SESSION, LOCKED).await?.try_into()?)
}

async fn property(bus: &Connection, path: &str, interface: &str, name: &str) -> Result<OwnedValue> {
    let reply = within(
        "reading from logind",
        bus.call_method(
            Some(LOGIN),
            path,
            Some(PROPERTIES),
            "Get",
            &(interface, name),
        ),
    )
    .await?;
    Ok(reply.body().deserialize()?)
}

async fn signals(
    bus: &Connection,
    path: &str,
    interface: &str,
    member: &str,
) -> Result<MessageStream> {
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(LOGIN)?
        .path(path)?
        .interface(interface)?
        .member(member)?
        .build();
    within(
        "subscribing to logind",
        MessageStream::for_match_rule(rule.to_owned(), bus, None),
    )
    .await
}

/// A message that cannot be read counts, since asking again costs little.
fn concerns_lock(message: &zbus::Message) -> bool {
    let body = message.body();
    match body.deserialize::<(String, HashMap<String, OwnedValue>, Vec<String>)>() {
        Ok((_, changed, invalidated)) => {
            changed.contains_key(LOCKED) || invalidated.iter().any(|name| name == LOCKED)
        }
        Err(_) => true,
    }
}
