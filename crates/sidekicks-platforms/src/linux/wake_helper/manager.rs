//! The system manager owns the alarms. Only instances of the installed calendar
//! template count. Register for completion before submitting a job, including a stop.

use std::path::Path;

use futures_util::StreamExt as _;
use zbus::proxy::{Builder, CacheProperties};
use zbus::zvariant::OwnedObjectPath;
use zbus::{Error, Proxy, Result};

use super::registration::{SOCKET_UNIT, TARGET, TIMER, UNITS};
use crate::bookings::MOST_WAKES;

const SYSTEMD: &str = "org.freedesktop.systemd1";
const UNIT: &str = "org.freedesktop.systemd1.Unit";

// ListUnitsByPatterns returns the name, description, load, active and sub state,
// followed unit, object path and current job's number, type and object path.
type Unit = (
    String,
    String,
    String,
    String,
    String,
    String,
    OwnedObjectPath,
    u32,
    String,
    OwnedObjectPath,
);

pub(super) struct Manager(Proxy<'static>);

impl Manager {
    pub(super) async fn open() -> Result<Self> {
        // Never take a bus address from the invoking user's environment.
        let bus = zbus::connection::Builder::address("unix:path=/run/dbus/system_bus_socket")?
            .build()
            .await?;
        let manager = Proxy::new(
            &bus,
            SYSTEMD,
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
        )
        .await?;
        manager.call_method("Subscribe", &()).await?;
        Ok(Self(manager))
    }

    pub(super) async fn reload(&self) -> Result<()> {
        let mut changes = self.0.receive_signal("Reloading").await?;
        self.0.call_method("Reload", &()).await?;
        while let Some(signal) = changes.next().await {
            if !signal.body().deserialize::<bool>()? {
                return Ok(());
            }
        }
        Err(Error::Failure(
            "the system manager closed during reload".into(),
        ))
    }

    async fn job(&self, method: &'static str, name: &str) -> Result<()> {
        let mut finished = self
            .0
            .receive_signal_with_args("JobRemoved", &[(2, name)])
            .await?;
        let job: OwnedObjectPath = self.0.call(method, &(name, "fail")).await?;
        while let Some(signal) = finished.next().await {
            let (_, removed, unit, result) = signal
                .body()
                .deserialize::<(u32, OwnedObjectPath, String, String)>()?;
            if removed == job && unit == name {
                return if result == "done" {
                    Ok(())
                } else {
                    Err(Error::Failure(format!(
                        "the system manager returned {result} for {name}"
                    )))
                };
            }
        }
        Err(Error::Failure(
            "the system manager closed before answering".into(),
        ))
    }

    async fn object(
        &self,
        path: OwnedObjectPath,
        interface: &'static str,
    ) -> Result<Proxy<'static>> {
        Builder::new(self.0.connection())
            .destination(SYSTEMD)?
            .path(path)?
            .interface(interface)?
            .cache_properties(CacheProperties::No)
            .build()
            .await
    }

    // A same-named transient, alias, drop-in or override is not ours to activate or stop.
    async fn require(&self, name: &str, source: &str) -> Result<Proxy<'static>> {
        // Hold even an inactive unit until this helper's one bus connection closes.
        self.0.call_method("RefUnit", &(name,)).await?;
        let path: OwnedObjectPath = self.0.call("GetUnit", &(name,)).await?;
        let unit = self.object(path, UNIT).await?;
        if unit.get_property::<String>("Id").await? != name
            || unit.get_property::<String>("LoadState").await? != "loaded"
            || Path::new(&unit.get_property::<String>("FragmentPath").await?)
                != Path::new(UNITS).join(source)
            || !unit
                .get_property::<Vec<String>>("DropInPaths")
                .await?
                .is_empty()
            || unit.get_property::<bool>("NeedDaemonReload").await?
        {
            return Err(Error::Failure(format!(
                "the system manager selected another {name}"
            )));
        }
        Ok(unit)
    }

    pub(super) async fn listening(&self) -> Result<bool> {
        let unit = self.require(SOCKET_UNIT, SOCKET_UNIT).await?;
        Ok(unit.get_property::<String>("SubState").await? == "listening")
    }

    pub(super) async fn socket(&self, install: bool) -> Result<()> {
        let unit = self.require(SOCKET_UNIT, SOCKET_UNIT).await?;
        self.job(
            if install { "RestartUnit" } else { "StopUnit" },
            SOCKET_UNIT,
        )
        .await?;
        let expected = if install { "listening" } else { "dead" };
        if unit.get_property::<String>("SubState").await? != expected {
            return Err(Error::Failure(
                "the wake socket did not change state".into(),
            ));
        }
        Ok(())
    }

    pub(super) async fn alarms(&self) -> Result<Vec<i64>> {
        let states: Vec<&str> = Vec::new();
        let pattern = TIMER.replace('@', "@*");
        let units: Vec<Unit> = self
            .0
            .call("ListUnitsByPatterns", &(states, vec![pattern]))
            .await?;
        let mut alarms = Vec::new();
        for (name, _, _, active, sub, _, _, job, _, _) in units {
            if job != 0 {
                return Err(Error::Failure("a wake is still changing".into()));
            }
            if active == "inactive" || active == "failed" {
                continue;
            }
            let Some(at) = name
                .split_once('@')
                .and_then(|(_, instance)| instance.strip_suffix(".timer"))
                .and_then(|seconds| seconds.parse::<i64>().ok())
                .filter(|at| *at > 0 && name == instance_name(*at))
            else {
                return Err(Error::Failure("unrecognized wake timer instance".into()));
            };
            if active != "active" || sub != "waiting" || alarms.len() >= MOST_WAKES {
                return Err(Error::Failure("unexpected wake timer state".into()));
            }
            self.require(&name, TIMER).await?;
            alarms.push(at);
        }
        Ok(alarms)
    }

    pub(super) async fn change(&self, wake_at: i64, start: bool) -> Result<()> {
        let name = instance_name(wake_at);
        let unit = self.require(&name, TIMER).await?;
        if start {
            self.require(TARGET, TARGET).await?;
            self.job("StartUnit", &name).await?;
            if unit.get_property::<String>("SubState").await? != "waiting" {
                return Err(Error::Failure("the wake timer was not armed".into()));
            }
        } else {
            self.job("StopUnit", &name).await?;
        }
        Ok(())
    }
}

fn instance_name(at: i64) -> String {
    TIMER.replace('@', &format!("@{at}"))
}
