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
/// Quiet intervals for consecutive failed panel sessions, bounded by local policy.
#[derive(Default)]
pub struct ReconnectDelay(u32);
impl ReconnectDelay {
    pub fn connected(&mut self) {
        self.0 = 0;
    }
    pub fn next_delay(&mut self) -> Duration {
        let delay = Duration::from_secs((5_u64 << self.0).min(60));
        self.0 = (self.0 + 1).min(4);
        delay
    }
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
    snapshot_complete: bool,
    saw_status_push: bool,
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
        let started = Instant::now();
        let deadline = started + Duration::from_secs(10);
        timeout_at(deadline, self.codec.send(&mut self.write, self.id, cmd)).await??;
        let mut logged_mismatch = false;
        let mut logged_early_encryption = false;
        loop {
            if Instant::now() >= deadline {
                return Err(ErrorKind::TimedOut.into());
            }
            let Some(frame) = timeout_at(deadline, self.codec.read(&mut self.read)).await?? else {
                if cmd != "RID" {
                    return Err(invalid());
                }
                // A leftover encrypted frame has no meaning before this session's RID.
                // Discard its complete envelope; only a validated, correlated RID can proceed.
                if !logged_early_encryption {
                    eprintln!("Panel waiting for RID; discarded pre-identity encrypted frame");
                    logged_early_encryption = true;
                }
                continue;
            };
            let id = frame.id;
            if id == self.id {
                #[cfg(feature = "session-trace")]
                if matches!(cmd, "RID" | "LCL" | "PNLSERD" | "DCN") || cmd.starts_with("RMT=") {
                    let verb = cmd.split('=').next().unwrap_or("");
                    eprintln!("Panel matched {verb} id={id} elapsed_ms={}", started.elapsed().as_millis());
                }
                return self.codec.accept(frame);
            }
            if id <= 49 {
                // An unrelated reply cannot complete this request or set the next frame's encoding.
                if !logged_mismatch {
                    let verb = cmd
                        .split(|c: char| !c.is_ascii_uppercase())
                        .next()
                        .unwrap_or("");
                    eprintln!("Panel {verb} waiting for reply {}, ignoring {id}", self.id);
                    logged_mismatch = true;
                }
                continue;
            }
            let value = self.codec.accept(frame)?;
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
        #[cfg(feature = "session-trace")]
        let received = Instant::now();
        self.codec.send(&mut self.write, id, "ACK").await?;
        #[cfg(feature = "session-trace")]
        if let Some((key, flags)) = msg.split_once('=') {
            if (key == "SSTT" || ["ZSTT","PSTT"].iter().any(|p| key.strip_prefix(p).is_some_and(|n| n.parse::<u16>().is_ok())))
                && flags.len() <= 48 && flags.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b,b'-'|b' ')) {
                eprintln!("Panel event id={id} {key}={flags} ack_write_us={}", received.elapsed().as_micros());
            }
        }
        if !self.saw_status_push
            && msg.split_once('=').is_some_and(|(key, _)| {
                key == "SSTT"
                    || ["PSTT", "ZSTT"].iter().any(|prefix| {
                        key.strip_prefix(prefix)
                            .is_some_and(|suffix| suffix.parse::<u16>().is_ok())
                    })
            })
        {
            self.saw_status_push = true;
            eprintln!("Panel status notification acknowledged on existing connection");
        }
        Ok(())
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
            || !code.bytes().all(|b| b.is_ascii_alphanumeric())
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
            snapshot_complete: false,
            saw_status_push: false,
        };
        let none = BTreeSet::new();
        let mut emit = |_| Ok(());
        let rid = session.query("RID", &none, &mut emit).await?;
        session
            .codec
            .identify(u16::from_str_radix(&rid, 16).map_err(|_| invalid())?);
        if session.request("LCL", &none, &mut emit).await? != "ACK" {
            return Err(io::Error::new(
                ErrorKind::ConnectionRefused,
                "panel declined local session",
            ));
        }
        match session
            .request(&format!("RMT={code}"), &none, &mut emit)
            .await
        {
            Ok(reply) if reply == "ACK" => (),
            Err(e) if !wire::is_rejection(&e) || e.kind() == ErrorKind::WouldBlock => {
                return Err(e);
            }
            _ => {
                return Err(io::Error::new(
                    ErrorKind::PermissionDenied,
                    "panel declined authentication",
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

    pub fn snapshot_complete(&self) -> bool {
        self.snapshot_complete
    }

    /// End an authenticated session at a transaction boundary. Never replay a command
    /// after a broken transport. Dropping self also closes TCP if logout fails.
    pub async fn disconnect(mut self) -> io::Result<()> {
        let reply = self
            .request("DCN", &BTreeSet::new(), &mut |_| Ok(()))
            .await?;
        if reply != "ACK" {
            return Err(io::Error::other("panel declined logout"));
        }
        eprintln!("Panel acknowledged logout");
        Ok(())
    }

    /// Carry out one controller request. The reply is sent, and taken, as soon as the panel's
    /// own status shows the requested arming mode: a status push during the command, or the
    /// readback after its ACK. Whatever is left unanswered is answered by the caller.
    async fn apply_target(
        &mut self,
        target: Target,
        reply: &mut Option<tokio::sync::oneshot::Sender<bool>>,
        partition: u16,
        selected: &BTreeSet<u16>,
        emit: &mut impl FnMut(Observation) -> io::Result<()>,
    ) -> io::Result<bool> {
        match target {
            Target::Partition(mode) => {
                let verb = match mode {
                    Mode::Stay => "STAY",
                    Mode::Away => "ARM",
                    Mode::Disarmed => "DISARM",
                };
                let started = Instant::now();
                let shown: std::cell::Cell<Option<Duration>> = std::cell::Cell::new(None);
                // A status that already shows the requested mode is the write taking effect,
                // so the controller hears of it then rather than when the ACK arrives.
                let mut watch = |observation: Observation| {
                    // Record the state first, so a read after the answer already shows it.
                    emit(observation)?;
                    if matches!(observation, Observation::Partition(p) if p.mode == Some(mode))
                        && shown.get().is_none()
                    {
                        shown.set(Some(started.elapsed()));
                        if let Some(reply) = reply.take() {
                            let _ = reply.send(true);
                        }
                    }
                    Ok(())
                };
                let answer = self
                    .request(&format!("{verb}={partition}"), selected, &mut watch)
                    .await;
                let acked = started.elapsed();
                let shown_before_ack = shown.get();
                let answer = match answer {
                    Ok(answer) => answer,
                    Err(e) => {
                        eprintln!(
                            "Panel {verb} failed after {} ms ({e}); mode shown at {:?} ms",
                            acked.as_millis(),
                            shown_before_ack.map(|d| d.as_millis())
                        );
                        return Err(e);
                    }
                };
                if answer != "ACK" {
                    eprintln!(
                        "Panel {verb} answered {} after {} ms; mode shown at {:?} ms",
                        if answer.len() <= 16 && answer.bytes().all(|b| b.is_ascii_alphanumeric()) { answer.as_str() } else { "other" },
                        acked.as_millis(),
                        shown_before_ack.map(|d| d.as_millis())
                    );
                    return Ok(false);
                }
                let flags = self
                    .query(&format!("PSTT{partition}?"), selected, &mut watch)
                    .await?;
                let actual = Partition::from_flags(&flags)?;
                watch(Observation::Partition(actual))?;
                eprintln!(
                    "Panel {verb}: mode shown at {:?} ms{}, ACK at {} ms, readback {:?} at {} ms",
                    shown.get().map(|d| d.as_millis()),
                    if shown_before_ack.is_some() { " (status push)" } else { "" },
                    acked.as_millis(),
                    actual.mode,
                    started.elapsed().as_millis()
                );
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
                if reply.as_ref().is_none_or(|r| r.is_closed()) || self.programming || self.rescan {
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
        session.snapshot_complete = false;
        session.partition = partition;
        if let Some(p) = partition {
            let flags = session.query("SSTT?", selected, &mut emit).await?;
            session.programming = flags.contains('I');
            emit(Observation::System(SystemStatus::from_flags(&flags)?))?;
            let flags = session
                .query(&format!("PSTT{p}?"), selected, &mut emit)
                .await?;
            let partition_status = Partition::from_flags(&flags)?;
            #[cfg(feature = "session-trace")]
            eprintln!("Panel partition snapshot mode={:?}", partition_status.mode);
            emit(Observation::Partition(partition_status))?;
        }
        for &n in selected {
            tokio::select! {
                biased;
                _ = &mut changed => return Ok(true),
                _ = std::future::ready(()) => (),
            }
            let status = session
                .query(&format!("ZSTT*{n}?"), selected, &mut emit)
                .await?;
            emit(observe(n, &status)?)?;
        }
        session.snapshot_complete = true;
        eprintln!("Panel snapshot complete");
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
                    let TargetRequest{target,reply}=cmd;
                    let mut reply=Some(reply);
                    let confirmed = match session.apply_target(target,&mut reply,p,selected,&mut emit).await {
                        Ok(confirmed) => confirmed,
                        Err(e) if wire::is_rejection(&e) => false,
                        Err(e) => return Err(e),
                    };
                    if let Some(reply)=reply{let _=reply.send(confirmed);}
                }
                frame=session.codec.read(&mut session.read)=>{
                    let frame = frame?.ok_or_else(invalid)?;
                    let id = frame.id;
                    if id <= 49 {
                        // There is no outstanding request while the monitor is idle.
                        continue;
                    }
                    let value = session.codec.accept(frame)?;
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
    fn reconnect_delay_caps_and_resets_after_healthy_traffic() {
        let mut retry = ReconnectDelay::default();
        for expected in [5, 10, 20, 40, 60, 60] {
            assert_eq!(retry.next_delay().as_secs(), expected);
        }
        retry.connected();
        assert_eq!(retry.next_delay().as_secs(), 5);
    }
    #[test]
    fn group_arming_does_not_imply_a_whole_partition_mode() {
        for flags in ["EA1", "EH2", "E3", "E4a"] {
            assert_eq!(Partition::from_flags(flags).unwrap().mode, None);
        }
        assert!(Partition::from_flags("E4a").unwrap().triggered);
    }

    async fn session_with(panel: tokio::net::TcpListener) -> (Session, TcpStream) {
        let address = panel.local_addr().unwrap();
        let (client, accepted) = tokio::join!(TcpStream::connect(address), panel.accept());
        let (r, w) = client.unwrap().into_split();
        let session = Session {
            read: BufReader::new(r),
            write: w,
            codec: Codec::default(),
            id: 0,
            partition: Some(1),
            programming: false,
            rescan: false,
            snapshot_complete: true,
            saw_status_push: false,
        };
        (session, accepted.unwrap().0)
    }

    async fn expect(panel: &mut BufReader<TcpStream>, codec: &mut Codec, id: u8, value: &str) {
        let frame = codec.read(panel).await.unwrap().unwrap();
        assert_eq!((frame.id, codec.accept(frame).unwrap().as_str()), (id, value));
    }

    #[tokio::test]
    async fn the_controller_hears_once_the_panel_shows_the_mode_before_its_ack() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut session, panel) = session_with(listener).await;
        let (reply, mut answered) = tokio::sync::oneshot::channel();
        let mut reply = Some(reply);
        let selected = BTreeSet::new();
        let panel_side = async move {
            let mut codec = Codec::default();
            let mut panel = BufReader::new(panel);
            expect(&mut panel, &mut codec, 1, "STAY=1").await;
            // The panel reports the new mode, then takes its time over the ACK.
            codec.send(panel.get_mut(), 50, "PSTT1=EH").await.unwrap();
            expect(&mut panel, &mut codec, 50, "ACK").await;
            let early = tokio::time::timeout(Duration::from_secs(1), &mut answered).await;
            assert_eq!(early.ok().and_then(Result::ok), Some(true), "answered before the ACK");
            codec.send(panel.get_mut(), 1, "ACK").await.unwrap();
            expect(&mut panel, &mut codec, 2, "PSTT1?").await;
            codec.send(panel.get_mut(), 2, "PSTT1=EH").await.unwrap();
        };
        let mut seen = Vec::new();
        let mut record = |o| {
            seen.push(o);
            Ok(())
        };
        let bridge_side = session.apply_target(
            Target::Partition(Mode::Stay),
            &mut reply,
            1,
            &selected,
            &mut record,
        );
        let (confirmed, ()) = tokio::join!(bridge_side, panel_side);
        assert!(confirmed.unwrap());
        assert!(reply.is_none(), "the early answer is the only one");
        assert_eq!(seen.len(), 2);
    }

    #[tokio::test]
    async fn without_a_status_push_the_readback_answers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (mut session, panel) = session_with(listener).await;
        let (reply, _answered) = tokio::sync::oneshot::channel();
        let mut reply = Some(reply);
        let selected = BTreeSet::new();
        let panel_side = async move {
            let mut codec = Codec::default();
            let mut panel = BufReader::new(panel);
            expect(&mut panel, &mut codec, 1, "ARM=1").await;
            codec.send(panel.get_mut(), 1, "ACK").await.unwrap();
            expect(&mut panel, &mut codec, 2, "PSTT1?").await;
            // Exit delay still reads as disarmed: not confirmed, nothing sent early.
            codec.send(panel.get_mut(), 2, "PSTT1=ER").await.unwrap();
        };
        let mut ignore = |_| Ok(());
        let bridge_side = session.apply_target(
            Target::Partition(Mode::Away),
            &mut reply,
            1,
            &selected,
            &mut ignore,
        );
        let (confirmed, ()) = tokio::join!(bridge_side, panel_side);
        assert!(!confirmed.unwrap());
        assert!(reply.is_some(), "left for the caller to answer with the failure");
    }
}
