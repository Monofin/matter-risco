//! One authenticated local session, with selected zone reads and ordered push updates.
pub mod inventory;
mod wire;
use std::{
    collections::BTreeSet,
    io::{self, ErrorKind},
    net::SocketAddr,
    time::Duration,
};
use tokio::{
    io::BufReader,
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    time::{Instant, timeout, timeout_at},
};
use wire::Codec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Zone {
    pub id: u16,
    pub open: bool,
    pub available: bool,
    pub armed: bool,
    pub bypassed: bool,
    pub alarmed: bool,
    pub low_battery: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Observation {
    Zone(Zone),
    ZoneUnavailable(u16),
    Partition(Partition),
    System(SystemStatus),
}
// Panel snapshot order is also the field order in the bridge diagnostic schema.
pub const SYSTEM_FLAGS: [u8; 8] = *b"BA123PCX";
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemStatus(u8);
impl SystemStatus {
    pub fn from_flags(flags: &str) -> io::Result<Self> {
        if flags.trim().is_empty()
            || !flags
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b' '))
        {
            return Err(invalid());
        }
        let mut bits = 0;
        for (i, c) in SYSTEM_FLAGS.iter().enumerate() {
            if flags.as_bytes().contains(c) {
                bits |= 1 << i;
            }
        }
        Ok(Self(bits))
    }
    pub fn flag(self, index: usize) -> bool {
        index < 8 && self.0 & (1 << index) != 0
    }
}
/// Current alarm indication is independent of the underlying arming mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Partition {
    pub mode: Option<Mode>,
    pub triggered: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Stay,
    Away,
    Disarmed,
}
impl Partition {
    pub fn from_flags(flags: &str) -> io::Result<Self> {
        if flags.is_empty()
            || !flags
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-'))
        {
            return Err(invalid());
        }
        let mode = if !flags.contains('E')
            || flags.contains(['1', '2', '3', '4'])
            || (flags.contains('A') && flags.contains('H'))
        {
            None
        } else if flags.contains('A') {
            Some(Mode::Away)
        } else if flags.contains('H') {
            Some(Mode::Stay)
        } else {
            Some(Mode::Disarmed)
        };
        Ok(Self {
            mode,
            triggered: flags.contains('E') && flags.contains('a'),
        })
    }
}
pub enum Target {
    Partition(Mode),
    Bypass { zone: u16, enabled: bool },
}
pub struct TargetRequest {
    pub target: Target,
    pub reply: tokio::sync::oneshot::Sender<bool>,
}
pub struct Settings {
    pub address: SocketAddr,
    pub expected_serial: String,
    pub zones: BTreeSet<u16>,
}
pub struct Session {
    read: BufReader<OwnedReadHalf>,
    write: OwnedWriteHalf,
    codec: Codec,
    id: u8,
    partition: Option<u16>,
    programming: bool,
    rescan: bool,
}
fn invalid() -> io::Error {
    io::Error::new(ErrorKind::InvalidData, "unexpected panel response")
}
/// Decode the zone flags from a snapshot or an unsolicited status report.
pub fn observe(zone: u16, flags: &str) -> io::Result<Observation> {
    if flags.is_empty()
        || !flags
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b' '))
    {
        return Err(invalid());
    }
    if flags.ends_with('N') {
        return Ok(Observation::ZoneUnavailable(zone));
    }
    Ok(Observation::Zone(Zone {
        id: zone,
        open: flags.contains('O'),
        available: !flags.contains(['L', 'C']),
        armed: flags.contains('A'),
        bypassed: flags.contains('Y'),
        alarmed: flags.contains('a'),
        low_battery: flags.contains('b'),
    }))
}
impl Session {
    async fn request(
        &mut self,
        cmd: &str,
        selected: &BTreeSet<u16>,
        emit: &mut impl FnMut(Observation) -> io::Result<()>,
    ) -> io::Result<String> {
        self.id = self.id % 49 + 1;
        let deadline = Instant::now() + Duration::from_secs(10);
        timeout_at(deadline, self.codec.send(&mut self.write, self.id, cmd)).await??;
        loop {
            let (id, value) = timeout_at(deadline, self.codec.read(&mut self.read)).await??;
            if id == self.id {
                return Ok(value);
            }
            if id <= 49 {
                return Err(invalid());
            }
            timeout_at(deadline, self.push(id, &value, selected, emit)).await??;
        }
    }
    async fn push(
        &mut self,
        id: u8,
        msg: &str,
        selected: &BTreeSet<u16>,
        emit: &mut impl FnMut(Observation) -> io::Result<()>,
    ) -> io::Result<()> {
        if id <= 49 {
            return Err(invalid());
        }
        if let Some((key, flags)) = msg.split_once('=') {
            if key == "SSTT" {
                emit(Observation::System(SystemStatus::from_flags(flags)?))?;
                let programming = flags.contains('I');
                self.rescan |= self.programming && !programming;
                self.programming = programming;
            }
            if let Some(p) = self.partition {
                if key == format!("PSTT{p}") {
                    emit(Observation::Partition(Partition::from_flags(flags)?))?;
                }
            }
            if let Some(s) = key.strip_prefix("ZSTT") {
                let n: u16 = s.parse().map_err(|_| invalid())?;
                if selected.contains(&n) {
                    emit(observe(n, flags)?)?
                }
            }
        }
        self.codec.send(&mut self.write, id, "ACK").await
    }
    async fn query(
        &mut self,
        cmd: &str,
        selected: &BTreeSet<u16>,
        emit: &mut impl FnMut(Observation) -> io::Result<()>,
    ) -> io::Result<String> {
        let v = self.request(cmd, selected, emit).await?;
        let (key, value) = v.split_once('=').ok_or_else(invalid)?;
        if key.replace(['*', '&'], "") != cmd.trim_end_matches('?').replace(['*', '&'], "") {
            return Err(invalid());
        }
        Ok(value.to_owned())
    }
}
/// Run until disconnect or caller cancellation. The caller invalidates its view whenever this returns.
pub async fn run_with_observer(
    settings: &Settings,
    code: &str,
    emit: impl FnMut(Observation) -> io::Result<()>,
) -> io::Result<()> {
    let (_tx, mut rx) = tokio::sync::mpsc::channel(1);
    run_session(settings, code, None, &mut rx, emit).await
}
pub async fn run_session(
    settings: &Settings,
    code: &str,
    partition: Option<u16>,
    commands: &mut tokio::sync::mpsc::Receiver<TargetRequest>,
    emit: impl FnMut(Observation) -> io::Result<()>,
) -> io::Result<()> {
    if settings.zones.contains(&0) {
        return Err(invalid());
    }
    let mut session = Session::connect(settings.address, &settings.expected_serial, code).await?;
    session
        .monitor(&settings.zones, partition, commands, false, emit)
        .await
}

impl Session {
    pub async fn connect(
        address: SocketAddr,
        expected_serial: &str,
        code: &str,
    ) -> io::Result<Self> {
        if code.is_empty()
            || !code.bytes().all(|b| b.is_ascii_digit())
            || code.len() > 32
            || expected_serial.is_empty()
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid panel configuration",
            ));
        }
        let stream = timeout(Duration::from_secs(10), TcpStream::connect(address)).await??;
        let (r, w) = stream.into_split();
        let mut session = Session {
            read: BufReader::new(r),
            write: w,
            codec: Codec::default(),
            id: 0,
            partition: None,
            programming: false,
            rescan: false,
        };
        let none = BTreeSet::new();
        let mut emit = |_| Ok(());
        let rid = session.query("RID", &none, &mut emit).await?;
        session
            .codec
            .identify(u16::from_str_radix(&rid, 16).map_err(|_| invalid())?);
        for cmd in ["LCL".to_owned(), format!("RMT={code}")] {
            if session.request(&cmd, &none, &mut emit).await? != "ACK" {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "panel declined session",
                ));
            }
        }
        if session.query("PNLSERD", &none, &mut emit).await? != expected_serial {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "unexpected enrolled panel",
            ));
        }
        Ok(session)
    }

    async fn apply_target(
        &mut self,
        cmd: &TargetRequest,
        partition: u16,
        selected: &BTreeSet<u16>,
        emit: &mut impl FnMut(Observation) -> io::Result<()>,
    ) -> io::Result<bool> {
        match cmd.target {
            Target::Partition(mode) => {
                let verb = match mode {
                    Mode::Stay => "STAY",
                    Mode::Away => "ARM",
                    Mode::Disarmed => "DISARM",
                };
                if self
                    .request(&format!("{verb}={partition}"), selected, emit)
                    .await?
                    != "ACK"
                {
                    return Ok(false);
                }
                let flags = self
                    .query(&format!("PSTT{partition}?"), selected, emit)
                    .await?;
                let actual = Partition::from_flags(&flags)?;
                emit(Observation::Partition(actual))?;
                Ok(actual.mode == Some(mode))
            }
            Target::Bypass { zone, enabled } => {
                if !selected.contains(&zone) || self.programming || self.rescan {
                    return Ok(false);
                }
                let query = format!("ZSTT*{zone}?");
                let status = observe(zone, &self.query(&query, selected, emit).await?)?;
                emit(status)?;
                let Observation::Zone(current) = status else {
                    return Ok(false);
                };
                if !current.available {
                    return Ok(false);
                }
                if current.bypassed == enabled {
                    return Ok(true);
                }
                if cmd.reply.is_closed() || self.programming || self.rescan {
                    return Ok(false);
                }
                // The panel only offers a toggle. Never replay it after an uncertain result.
                if self
                    .request(&format!("ZBYPAS={zone}"), selected, emit)
                    .await?
                    != "ACK"
                {
                    return Ok(false);
                }
                let status = observe(zone, &self.query(&query, selected, emit).await?)?;
                emit(status)?;
                Ok(matches!(status,Observation::Zone(z) if z.available && z.bypassed==enabled))
            }
        }
    }

    pub async fn monitor(
        &mut self,
        selected: &BTreeSet<u16>,
        partition: Option<u16>,
        commands: &mut tokio::sync::mpsc::Receiver<TargetRequest>,
        refresh_after_programming: bool,
        emit: impl FnMut(Observation) -> io::Result<()>,
    ) -> io::Result<()> {
        self.monitor_until(
            selected,
            partition,
            commands,
            refresh_after_programming,
            std::future::pending(),
            emit,
        )
        .await
        .map(|_| ())
    }

    /// A topology change can hand the session back only between complete transactions.
    /// True means the caller requested the handoff; false requests fresh discovery.
    pub async fn monitor_until(
        &mut self,
        selected: &BTreeSet<u16>,
        partition: Option<u16>,
        commands: &mut tokio::sync::mpsc::Receiver<TargetRequest>,
        refresh_after_programming: bool,
        changed: impl Future<Output = ()>,
        mut emit: impl FnMut(Observation) -> io::Result<()>,
    ) -> io::Result<bool> {
        tokio::pin!(changed);
        let session = self;
        session.partition = partition;
        if let Some(p) = partition {
            let flags = session.query("SSTT?", selected, &mut emit).await?;
            session.programming = flags.contains('I');
            emit(Observation::System(SystemStatus::from_flags(&flags)?))?;
            let flags = session
                .query(&format!("PSTT{p}?"), selected, &mut emit)
                .await?;
            emit(Observation::Partition(Partition::from_flags(&flags)?))?;
        }
        for &n in selected {
            let status = session
                .query(&format!("ZSTT*{n}?"), selected, &mut emit)
                .await?;
            emit(observe(n, &status)?)?;
        }
        let mut heartbeat = Instant::now() + Duration::from_secs(5);
        loop {
            if refresh_after_programming && std::mem::take(&mut session.rescan) {
                return Ok(false);
            }
            tokio::select! {
                _=&mut changed=> return Ok(true),
                cmd=commands.recv(), if partition.is_some()=>{
                    let Some(cmd)=cmd else{return Err(io::Error::new(ErrorKind::BrokenPipe,"command owner stopped"))};
                    if cmd.reply.is_closed(){continue}
                    let p=partition.expect("partition selected");
                    let confirmed=session.apply_target(&cmd,p,selected,&mut emit).await?;
                    let _=cmd.reply.send(confirmed);
                }
                frame=session.codec.read(&mut session.read)=>{
                    let(id,value)=frame?;
                    timeout(Duration::from_secs(10),session.push(id,&value,selected,&mut emit)).await??;
                }
                _=tokio::time::sleep_until(heartbeat)=>{
                    session.query("CLOCK",selected,&mut emit).await?;
                    heartbeat=Instant::now()+Duration::from_secs(5);
                }
            }
        }
    }
}
/// Convenience entry point for infallible in-process observers.
pub async fn run(
    settings: &Settings,
    code: &str,
    mut emit: impl FnMut(Observation),
) -> io::Result<()> {
    run_with_observer(settings, code, |observation| {
        emit(observation);
        Ok(())
    })
    .await
}

#[cfg(test)]
mod partition_tests {
    use super::*;
    #[test]
    fn group_arming_does_not_imply_a_whole_partition_mode() {
        for flags in ["EA1", "EH2", "E3", "E4a"] {
            assert_eq!(Partition::from_flags(flags).unwrap().mode, None);
        }
        assert!(Partition::from_flags("E4a").unwrap().triggered);
    }
}
