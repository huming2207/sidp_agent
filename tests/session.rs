//! Session regressions using scripted complete-frame transport boundaries.
use prost::Message as _;
use sidp_agent::{
    codec::{EVENT, Frame, LOG, RESPONSE},
    power,
    session::{CAP_HW_BP, CAP_STEP, ResetKind, Session},
    transport::Transport,
};
use std::{
    cell::RefCell,
    collections::VecDeque,
    io,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Default)]
struct Wire {
    sent: Vec<Frame>,
    incoming: VecDeque<Frame>,
    closed: bool,
}
struct Script(Rc<RefCell<Wire>>);
impl Transport for Script {
    fn send(&mut self, frame: &Frame, _: Duration) -> io::Result<()> {
        self.0.borrow_mut().sent.push(frame.clone());
        Ok(())
    }
    fn receive(&mut self, _: Duration) -> io::Result<Option<Frame>> {
        Ok(self.0.borrow_mut().incoming.pop_front())
    }
    fn close(&mut self) {
        self.0.borrow_mut().closed = true;
    }
}
fn response(opcode: u16, id: u32, body: &[u8]) -> Frame {
    let mut payload = vec![0; 4];
    payload.extend(body);
    Frame {
        kind: RESPONSE,
        opcode,
        id,
        payload,
    }
}
fn stopped(id: u32, flags: bool) -> Frame {
    let mut p = id.to_le_bytes().to_vec();
    p.extend([0, 0, 4, 0]);
    p.extend([0; 16]);
    p.extend(2u16.to_le_bytes());
    p.extend(4u16.to_le_bytes());
    p.extend(0x20000100u64.to_le_bytes());
    p.extend([0, 0, 4, if flags { 1 } else { 0 }]);
    p.extend(7u32.to_le_bytes());
    p.extend([13, 0, 4, 0]);
    p.extend(0x20000100u32.to_le_bytes());
    p.extend([1, 2, 3, 4]);
    Frame {
        kind: EVENT,
        opcode: 0x80,
        id: 0,
        payload: p,
    }
}
fn attach_frames(flags: u8) -> [Frame; 2] {
    let mut info = vec![1, 3, 32, 0];
    info.extend((CAP_HW_BP | CAP_STEP | 1).to_le_bytes());
    info.extend([0; 12]);
    info.extend(2u16.to_le_bytes());
    info.extend(0u16.to_le_bytes());
    info.extend(1u16.to_le_bytes());
    info.extend(64u16.to_le_bytes());
    info.extend(0x20000000u64.to_le_bytes());
    info.extend(0x1000u64.to_le_bytes());
    info.extend([1, flags, 0, 0]);
    [response(1, 1, &info), stopped(1, false)]
}
fn unattached(flags: u8) -> (Session<Script>, Rc<RefCell<Wire>>) {
    let wire = Rc::new(RefCell::new(Wire::default()));
    wire.borrow_mut().incoming.extend(attach_frames(flags));
    let session = Session::new(Script(wire.clone()), Duration::from_millis(20));
    (session, wire)
}
fn setup(flags: u8) -> (Session<Script>, Rc<RefCell<Wire>>) {
    let (mut session, wire) = unattached(flags);
    session.attach().unwrap();
    (session, wire)
}
#[test]
fn attach_requests_connect_under_reset_only_when_asked() {
    let (_session, wire) = setup(15);
    assert_eq!(wire.borrow().sent[0].payload[4], 0);
    let (mut session, wire) = unattached(15);
    session.attach_under_reset().unwrap();
    assert_eq!(wire.borrow().sent[0].payload[4], 1);
}
#[test]
fn snapshot_hits_and_run_invalidation() {
    let (mut session, wire) = setup_with_flash(0x0800_0000, 0x4_0000);
    assert_eq!(session.read_registers(&[0, 13]).unwrap()[&0], Some(7));
    let mut bytes = [0; 4];
    session.read_memory(0x20000100, &mut bytes).unwrap();
    assert_eq!(bytes, [1, 2, 3, 4]);
    assert_eq!(session.request_count(), 1);
    session.add_breakpoint(0x0800_0000).unwrap();
    assert_eq!(wire.borrow().sent.len(), 1);
    wire.borrow_mut().incoming.push_back(response(0x20, 2, &[]));
    session.run(false).unwrap();
    assert!(session.stop().is_none());
    assert!(session.read_memory(0x20000100, &mut bytes).is_err());
    let req = wire.borrow().sent[1].clone();
    assert_eq!(req.payload.len(), 40);
    assert_eq!(&req.payload[20..24], &[1, 0, 0, 0]);
    wire.borrow_mut().incoming.push_back(stopped(2, true));
    session.poll(Duration::from_millis(1)).unwrap();
    assert_eq!(session.read_registers(&[0]).unwrap()[&0], None);
    assert_eq!(session.request_count(), 2);
}
#[test]
fn hardware_breakpoints_in_ram_are_refused() {
    // RAM is executable, but the FPB matches only below 0x20000000: RUN would
    // refuse it, which GDB can only take as fatal
    let (mut session, _) = setup_with_flash(0x0800_0000, 0x4_0000);
    let e = session.add_breakpoint(0x2000_0100).unwrap_err();
    assert!(e.to_string().contains("below 0x20000000"), "{e}");
    session.add_breakpoint(0x0800_0100).unwrap();
}
#[test]
fn timeout_and_wrong_response_close_without_replay() {
    for wrong_id in [false, true] {
        let (mut session, wire) = setup(7);
        if wrong_id {
            wire.borrow_mut()
                .incoming
                .push_back(response(0x10, 99, &[]));
        }
        assert!(session.read_memory(0x20000000, &mut [0; 4]).is_err());
        assert!(session.is_closed());
        assert!(session.stop().is_none());
        assert!(wire.borrow().closed);
        assert!(session.attach().is_err());
        assert_eq!(wire.borrow().sent.len(), 2);
    }
}
#[test]
fn volatile_snapshot_is_never_used() {
    let (mut session, wire) = setup(31);
    let mut body = 0x20000100u64.to_le_bytes().to_vec();
    body.extend(4u32.to_le_bytes());
    body.extend([9; 4]);
    wire.borrow_mut()
        .incoming
        .push_back(response(0x10, 2, &body));
    let mut out = [0; 4];
    session.read_memory(0x20000100, &mut out).unwrap();
    assert_eq!(out, [9; 4]);
    assert_eq!(session.request_count(), 2);
}
#[test]
fn failed_write_invalidates_snapshot() {
    let (mut session, wire) = setup(15);
    let mut error = response(0x12, 2, &[]);
    error.payload = 21i32.to_le_bytes().to_vec();
    wire.borrow_mut().incoming.push_back(error);
    assert!(session.write_memory(0x20000100, &[8]).is_err());
    assert!(session.stop().unwrap().stack.is_empty());
    assert!(session.stop().unwrap().registers.is_empty());
}
#[test]
fn chunks_obey_advertised_limit() {
    let (mut session, wire) = setup(7);
    for (id, addr, len) in [(2, 0x20000000u64, 64u32), (3, 0x20000040, 6)] {
        let mut body = addr.to_le_bytes().to_vec();
        body.extend(len.to_le_bytes());
        body.extend(vec![0x5a; len as usize]);
        wire.borrow_mut()
            .incoming
            .push_back(response(0x10, id, &body));
    }
    let mut out = [0; 70];
    session.read_memory(0x20000000, &mut out).unwrap();
    assert_eq!(out, [0x5a; 70]);
    assert_eq!(session.request_count(), 3);
}
#[test]
fn stale_and_malformed_events_are_fatal() {
    for frame in [
        stopped(1, false),
        Frame {
            kind: EVENT,
            opcode: 0x80,
            id: 0,
            payload: vec![0; 4],
        },
    ] {
        let (mut session, wire) = setup(15);
        wire.borrow_mut().incoming.push_back(frame);
        assert!(session.poll(Duration::from_millis(1)).is_err());
        assert!(session.is_closed());
    }
}
#[test]
fn reset_halt_waits_for_the_new_stop() {
    let (mut session, wire) = setup(15);
    wire.borrow_mut()
        .incoming
        .extend([response(0x22, 2, &[]), stopped(2, false)]);
    session.reset_halt(ResetKind::Nrst).unwrap();
    assert_eq!(session.stop().unwrap().id, 2);
    assert_eq!(wire.borrow().sent[1].opcode, 0x22);
    assert_eq!(&wire.borrow().sent[1].payload, &[2, 0, 0, 0]);
}
#[test]
fn failed_reset_keeps_the_session_open() {
    let (mut session, wire) = setup(15);
    let mut unsupported = response(0x22, 2, &[]);
    unsupported.payload = 3i32.to_le_bytes().to_vec();
    wire.borrow_mut().incoming.push_back(unsupported);
    assert!(session.reset_halt(ResetKind::System).is_err());
    assert!(!session.is_closed());
    assert_eq!(session.stop().unwrap().id, 1);
}
#[test]
fn a_reset_that_fails_on_the_target_forgets_the_old_stop() {
    let (mut session, wire) = setup(15);
    let mut timed_out = response(0x22, 2, &[]);
    timed_out.payload = 5i32.to_le_bytes().to_vec(); // STATUS_TIMEOUT: the target is lost
    wire.borrow_mut().incoming.push_back(timed_out);
    assert!(session.reset_halt(ResetKind::Nrst).is_err());
    assert!(!session.is_closed());
    assert!(session.stop().is_none());
}
#[test]
fn detach_closes_the_physical_connection() {
    let (mut session, wire) = setup(15);
    wire.borrow_mut().incoming.push_back(response(2, 2, &[]));
    session.detach(false).unwrap();
    assert!(session.is_closed());
    assert_eq!(&wire.borrow().sent[1].payload, &[1, 0, 0, 0]);
}

#[test]
fn target_running_response_discards_old_stop_cache() {
    let (mut session, wire) = setup(15);
    let mut running = response(0x10, 2, &[]);
    running.payload = 10i32.to_le_bytes().to_vec();
    wire.borrow_mut().incoming.push_back(running);
    assert!(session.read_memory(0x20000000, &mut [0; 4]).is_err());
    assert!(session.stop().is_none());
    assert!(session.read_registers(&[0]).is_err());
    assert!(!session.is_closed());
    // A later unsolicited stop can establish a new valid generation.
    wire.borrow_mut().incoming.push_back(stopped(2, false));
    session.poll(Duration::from_millis(1)).unwrap();
    assert_eq!(session.stop().unwrap().id, 2);
}
fn power_data(seq: u32) -> Frame {
    let mut payload = seq.to_le_bytes().to_vec();
    payload.extend(1000u64.to_le_bytes());
    payload.extend([1, 0, 0, 0]);
    payload.extend([2, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    payload.extend([20, 0, 0x40, 0x0a]);
    Frame {
        kind: LOG,
        opcode: power::POWER_DATA,
        id: 0,
        payload,
    }
}
#[test]
fn power_frames_reach_the_sink_during_requests() {
    let (mut session, wire) = setup(15);
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    session.set_power_sink(Some(Box::new(move |message| {
        sink.lock().unwrap().push(message);
    })));

    let stopped = power::Stopped {
        reason: power::StopReason::StopNoSupply as i32,
        samples: 1,
        dropped_frames: 0,
    };
    let stop = power::StopResponse {
        samples: 1,
        dropped_frames: 0,
    };
    wire.borrow_mut().incoming.extend([
        power_data(0),
        Frame {
            kind: EVENT,
            opcode: power::POWER_STOPPED,
            id: 0,
            payload: stopped.encode_to_vec(),
        },
        response(power::POWER_STOP, 2, &stop.encode_to_vec()),
    ]);
    assert_eq!(session.power_stop().unwrap(), stop);
    assert!(!session.is_closed());

    let received = received.lock().unwrap();
    assert_eq!(received.len(), 2);
    let power::Message::Data(frame) = &received[0] else {
        panic!("expected data first");
    };
    assert_eq!(frame.runs[0].range, power::Range::High);
    assert_eq!(frame.runs[0].samples[0].shunt, 20);
    assert_eq!(received[1], power::Message::Stopped(stopped));
}
#[test]
fn power_frames_without_a_sink_are_discarded() {
    let (mut session, wire) = setup(15);
    wire.borrow_mut().incoming.push_back(power_data(0));
    session.poll(Duration::from_millis(1)).unwrap();
    assert!(!session.is_closed());

    let mut malformed = power_data(1);
    malformed.payload.pop();
    wire.borrow_mut().incoming.push_back(malformed);
    assert!(session.poll(Duration::from_millis(1)).is_err());
    assert!(session.is_closed());
}

/// Attach with RAM and a flash region at `flash_start`, `flash_len` bytes.
fn setup_with_flash(flash_start: u64, flash_len: u64) -> (Session<Script>, Rc<RefCell<Wire>>) {
    let mut info = vec![1, 3, 32, 0];
    info.extend((CAP_HW_BP | CAP_STEP | 1).to_le_bytes());
    info.extend([0; 12]);
    info.extend(2u16.to_le_bytes());
    info.extend(0u16.to_le_bytes());
    info.extend(2u16.to_le_bytes());
    info.extend(64u16.to_le_bytes());
    info.extend(0x20000000u64.to_le_bytes());
    info.extend(0x1000u64.to_le_bytes());
    info.extend([1, 15, 0, 0]);
    info.extend(flash_start.to_le_bytes());
    info.extend(flash_len.to_le_bytes());
    info.extend([2, 5, 0, 0]); // flash: read, execute
    let wire = Rc::new(RefCell::new(Wire::default()));
    wire.borrow_mut()
        .incoming
        .extend([response(1, 1, &info), stopped(1, false)]);
    let mut session = Session::new(Script(wire.clone()), Duration::from_millis(20));
    session.attach().unwrap();
    (session, wire)
}

/// Queues the answer to memory read `id`: byte i of the target is `i as u8`.
fn answer_read(wire: &Rc<RefCell<Wire>>, id: u32, address: u64, len: u32) {
    let mut body = address.to_le_bytes().to_vec();
    body.extend(len.to_le_bytes());
    body.extend((0..len).map(|i| (address as u32 + i) as u8));
    wire.borrow_mut()
        .incoming
        .push_back(response(0x10, id, &body));
}

/// Address and length of the last memory read sent.
fn last_read(wire: &Rc<RefCell<Wire>>) -> (u64, u32) {
    let sent = wire.borrow().sent.last().unwrap().payload.clone();
    (
        u64::from_le_bytes(sent[4..12].try_into().unwrap()),
        u32::from_le_bytes(sent[12..16].try_into().unwrap()),
    )
}

#[test]
fn flash_reads_are_cached_until_the_target_runs() {
    let (mut session, wire) = setup_with_flash(0x0800_0000, 0x4_0000);
    session.set_flash_cache(true);
    answer_read(&wire, 2, 0x0800_0000, 64);
    let mut word = [0; 4];
    session.read_memory(0x0800_0004, &mut word).unwrap();
    assert_eq!(word, [4, 5, 6, 7]);
    assert_eq!(last_read(&wire), (0x0800_0000, 64));
    // GDB's repeated small reads around the PC: no more requests.
    let mut half = [0; 2];
    for address in [0x0800_0000, 0x0800_0002, 0x0800_0004] {
        session.read_memory(address, &mut half).unwrap();
        assert_eq!(half, [address as u8, address as u8 + 1]);
    }
    assert_eq!(session.request_count(), 2); // attach and one block
    // Spanning two blocks reads only the missing one.
    answer_read(&wire, 3, 0x0800_0040, 64);
    session.read_memory(0x0800_003e, &mut word).unwrap();
    assert_eq!(word, [0x3e, 0x3f, 0x40, 0x41]);
    assert_eq!(last_read(&wire), (0x0800_0040, 64));
    assert_eq!(session.request_count(), 3);

    // Running ends the stop, and the cache with it.
    wire.borrow_mut().incoming.push_back(response(0x20, 4, &[]));
    session.run(true).unwrap();
    wire.borrow_mut().incoming.push_back(stopped(2, false));
    session.poll(Duration::from_millis(1)).unwrap();
    answer_read(&wire, 5, 0x0800_0000, 64);
    session.read_memory(0x0800_0004, &mut word).unwrap();
    assert_eq!(session.request_count(), 5); // run, then the block again
}

#[test]
fn flash_cache_blocks_stay_inside_the_region() {
    let (mut session, wire) = setup_with_flash(0x0800_0010, 0x20);
    session.set_flash_cache(true);
    answer_read(&wire, 2, 0x0800_0010, 0x20);
    let mut word = [0; 4];
    session.read_memory(0x0800_0014, &mut word).unwrap();
    assert_eq!(word, [0x14, 0x15, 0x16, 0x17]);
    assert_eq!(last_read(&wire), (0x0800_0010, 0x20));
}

#[test]
fn flash_reads_are_exact_with_the_cache_off() {
    let (mut session, wire) = setup_with_flash(0x0800_0000, 0x4_0000);
    assert!(!session.flash_cache());
    let mut word = [0; 4];
    for id in [2, 3] {
        answer_read(&wire, id, 0x0800_0004, 4);
        session.read_memory(0x0800_0004, &mut word).unwrap();
        assert_eq!(last_read(&wire), (0x0800_0004, 4));
    }
    assert_eq!(session.request_count(), 3); // attach and both reads
}

fn incident_part(id: u32, total: u32, data: &[u8]) -> Frame {
    let part = sidp_agent::agent::proto::IncidentReadResponse {
        total,
        data: data.to_vec(),
    };
    response(sidp_agent::agent::INCIDENT_READ, id, &part.encode_to_vec())
}

#[test]
fn an_incident_that_grows_while_read_is_read_again() {
    let wire = Rc::new(RefCell::new(Wire::default()));
    wire.borrow_mut().incoming.extend([
        incident_part(1, 6000, &[1; 4096]),
        incident_part(2, 6100, &[2; 1904]), // appended to meanwhile
        incident_part(3, 6100, &[3; 4096]),
        incident_part(4, 6100, &[4; 2004]),
    ]);
    let mut session = Session::new(Script(wire.clone()), Duration::from_millis(20));
    let data = session.incident_read(5).unwrap();
    assert_eq!(data.len(), 6100);
    assert_eq!((data[0], data[6099]), (3, 4)); // all from the second read
    assert!(!wire.borrow().closed);
}

#[test]
fn a_capture_replaced_while_read_is_refused() {
    let wire = Rc::new(RefCell::new(Wire::default()));
    let part = |id, total, data: &[u8]| {
        let p = sidp_agent::agent::proto::CaptureReadResponse {
            total,
            data: data.to_vec(),
        };
        response(sidp_agent::agent::CAPTURE_READ, id, &p.encode_to_vec())
    };
    wire.borrow_mut()
        .incoming
        .extend([part(1, 5000, &[1; 4096]), part(2, 4500, &[2; 404])]);
    let mut session = Session::new(Script(wire.clone()), Duration::from_millis(20));
    let e = session.capture_read(3).unwrap_err();
    assert!(e.to_string().contains("replaced"), "{e}");
}

fn login_reply(id: u32, payload: sidp_agent::login::messages::Sec2Payload) -> Frame {
    let data = sidp_agent::login::messages::SessionData {
        sec_ver: 2,
        sec2: Some(payload),
    };
    response(sidp_agent::manage::LOGIN, id, &data.encode_to_vec())
}

fn challenge() -> sidp_agent::login::messages::Sec2Payload {
    sidp_agent::login::messages::Sec2Payload {
        msg: 1,
        sr0: Some(sidp_agent::login::messages::Response0 {
            status: 0,
            device_pubkey: vec![5; 384],
            device_salt: vec![1; 16],
        }),
        ..Default::default()
    }
}

#[test]
fn a_device_that_cannot_prove_the_password_is_disconnected() {
    let wire = Rc::new(RefCell::new(Wire::default()));
    wire.borrow_mut().incoming.extend([
        login_reply(1, challenge()),
        login_reply(
            2,
            sidp_agent::login::messages::Sec2Payload {
                msg: 3,
                sr1: Some(sidp_agent::login::messages::Response1 {
                    status: 0,
                    device_proof: vec![0; 64],
                    ..Default::default()
                }),
                ..Default::default()
            },
        ),
    ]);
    let mut session = Session::new(Script(wire.clone()), Duration::from_millis(20));
    let e = session.login("secret").unwrap_err();
    assert!(e.to_string().contains("could not prove"), "{e}");
    assert!(wire.borrow().closed);
}

#[test]
fn a_login_reply_of_the_wrong_kind_is_refused() {
    let wire = Rc::new(RefCell::new(Wire::default()));
    let mut wrong = challenge();
    wrong.msg = 3; // response 1 where response 0 belongs
    wire.borrow_mut().incoming.push_back(login_reply(1, wrong));
    let mut session = Session::new(Script(wire.clone()), Duration::from_millis(20));
    assert!(session.login("secret").is_err());
    assert!(wire.borrow().closed);
}

#[test]
fn a_zero_measurement_ends_when_the_profiler_stops_by_itself() {
    let (mut session, wire) = setup(15);
    let stopped = power::Stopped {
        reason: power::StopReason::StopNoSupply as i32,
        samples: 0,
        dropped_frames: 0,
    };
    wire.borrow_mut().incoming.extend([
        response(
            power::POWER_START,
            2,
            &power::StartResponse::default().encode_to_vec(),
        ),
        Frame {
            kind: EVENT,
            opcode: power::POWER_STOPPED,
            id: 0,
            payload: stopped.encode_to_vec(),
        },
    ]);
    let started = std::time::Instant::now();
    let e = session
        .power_measure_zero(
            &power::PowerInfo::default(),
            Duration::from_secs(2),
            Duration::from_secs(3),
        )
        .unwrap_err();
    assert!(e.to_string().contains("no supply"), "{e}");
    assert!(started.elapsed() < Duration::from_secs(1)); // not the 5 s it asked for
}

/// GDB's bytes for `packet`: $packet#checksum.
fn gdb_packet(packet: &str) -> Vec<u8> {
    let sum = packet.bytes().fold(0u8, |a, b| a.wrapping_add(b));
    format!("${packet}#{sum:02x}").into_bytes()
}

/// A device that answers each request when it is sent: `replies` are the
/// frames for each opcode, in order.
struct Answering {
    wire: Rc<RefCell<Wire>>,
    replies: Vec<(u16, Vec<Frame>)>,
}
impl Transport for Answering {
    fn send(&mut self, frame: &Frame, _: Duration) -> io::Result<()> {
        let mut wire = self.wire.borrow_mut();
        wire.sent.push(frame.clone());
        if let Some(i) = self.replies.iter().position(|(op, _)| *op == frame.opcode) {
            let (_, frames) = self.replies.remove(i);
            // A response carries the id of the request it answers
            wire.incoming.extend(frames.into_iter().map(|mut f| {
                if f.kind == RESPONSE {
                    f.id = frame.id;
                }
                f
            }));
        }
        Ok(())
    }
    fn receive(&mut self, _: Duration) -> io::Result<Option<Frame>> {
        Ok(self.wire.borrow_mut().incoming.pop_front())
    }
    fn close(&mut self) {
        self.wire.borrow_mut().closed = true;
    }
}

#[test]
fn a_ctrl_c_while_halted_isnt_reported_after_the_next_continue() {
    use std::io::{Read, Write};
    let wire = Rc::new(RefCell::new(Wire::default()));
    let mut breakpoint = stopped(2, false);
    breakpoint.payload[6] = 1; // reason: breakpoint
    let [attached, first_stop] = attach_frames(15);
    let mut already_halted = response(0x21, 2, &[]);
    already_halted.payload = 11i32.to_le_bytes().to_vec();
    let transport = Answering {
        wire: wire.clone(),
        replies: vec![
            (1, vec![attached, first_stop]),
            (0x20, vec![response(0x20, 2, &[]), breakpoint]), // RUN, then the stop
            (2, vec![response(2, 3, &[])]),                   // DETACH
            (0x21, vec![already_halted]),                     // HALT, if it is sent
        ],
    };
    let mut session = Session::new(transport, Duration::from_millis(20));
    session.attach().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let gdb = std::thread::spawn(move || {
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let mut seen = Vec::new();
        let mut read = |stream: &mut std::net::TcpStream| {
            let mut buf = [0; 512];
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                seen.extend(&buf[..n]);
            }
        };
        stream.write_all(&[0x03]).unwrap(); // ^C with the target halted
        read(&mut stream);
        stream.write_all(&gdb_packet("c")).unwrap();
        read(&mut stream);
        stream.write_all(b"+").unwrap();
        stream.write_all(&gdb_packet("D")).unwrap();
        read(&mut stream);
        String::from_utf8_lossy(&seen).into_owned()
    });
    sidp_agent::gdb::serve(listener, session, false).unwrap();
    let seen = gdb.join().unwrap();
    assert!(
        seen.contains("S05") || seen.contains("T05"),
        "the breakpoint's stop: {seen}"
    );
    assert!(
        !seen.contains("T02") && !seen.contains("S02"),
        "a stale SIGINT: {seen}"
    );
}

#[test]
fn a_continue_that_passes_a_signal_runs_the_target() {
    use std::io::{Read, Write};
    let wire = Rc::new(RefCell::new(Wire::default()));
    let mut breakpoint = stopped(2, false);
    breakpoint.payload[6] = 1;
    let [attached, first_stop] = attach_frames(15);
    let transport = Answering {
        wire: wire.clone(),
        replies: vec![
            (1, vec![attached, first_stop]),
            (0x20, vec![response(0x20, 0, &[]), breakpoint]),
            (2, vec![response(2, 0, &[])]),
        ],
    };
    let mut session = Session::new(transport, Duration::from_millis(20));
    session.attach().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let gdb = std::thread::spawn(move || {
        let mut stream = std::net::TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_millis(300)))
            .unwrap();
        let mut seen = Vec::new();
        let mut read = |stream: &mut std::net::TcpStream| {
            let mut buf = [0; 512];
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 {
                    break;
                }
                seen.extend(&buf[..n]);
            }
        };
        // What GDB sends to continue after a fault it reported as SIGSEGV
        stream.write_all(&gdb_packet("vCont;C0b")).unwrap();
        read(&mut stream);
        stream.write_all(b"+").unwrap();
        stream.write_all(&gdb_packet("D")).unwrap();
        read(&mut stream);
        String::from_utf8_lossy(&seen).into_owned()
    });
    sidp_agent::gdb::serve(listener, session, false).unwrap();
    let seen = gdb.join().unwrap();
    assert!(seen.contains("S05") || seen.contains("T05"), "{seen}");
    assert!(wire.borrow().sent.iter().any(|f| f.opcode == 0x20)); // RUN was sent
}
