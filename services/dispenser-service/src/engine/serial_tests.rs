//! Exercise the real exchange path over a pseudo-terminal, including split and
//! delayed bytes. Protocol FakeSerial tests bypass transport echo filtering.
use super::*;
use serialport::SerialPort;
use std::io::Read;

fn exchange(protocol: Protocol, echo: bool, out: Vec<u8>, chunks: Vec<(u64, Vec<u8>)>) -> Vec<u8> {
    let mut cfg: SiteConfig =
        serde_json::from_str(include_str!("../../site.config.texnouz-bluesky.json")).unwrap();
    cfg.connection.protocol = protocol;
    cfg.connection.texnouz_echo = echo;
    cfg.connection.response_timeout_ms = 300;
    let (mut dispenser, mut adapter) = serialport::TTYPort::pair().unwrap();
    dispenser.set_timeout(Duration::from_secs(2)).unwrap();
    adapter.set_timeout(Duration::from_millis(300)).unwrap();
    let serial = ReconnectingSerial {
        connection: cfg.connection,
        port: Mutex::new(Some(Box::new(adapter))),
        last_open_fail_log: Mutex::new(None),
    };
    let expected = out.clone();
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let mut sent = vec![0; expected.len()];
        dispenser.read_exact(&mut sent).unwrap();
        assert_eq!(sent, expected);
        for (delay_ms, bytes) in chunks {
            std::thread::sleep(Duration::from_millis(delay_ms));
            dispenser.write_all(&bytes).unwrap();
        }
        // Keep the master open until the exchange ends; closing it creates EIO.
        let _ = finished_rx.recv_timeout(Duration::from_secs(2));
    });
    let received = serial.exchange(&out).unwrap();
    finished_tx.send(()).unwrap();
    worker.join().unwrap();
    received
}

fn noisy(bytes: &[u8]) -> Vec<u8> {
    // Includes a plausible but incomplete header before the real frame.
    [vec![0, 0xFF, 0xF5, 1, 0xAF], bytes.to_vec()].concat()
}

#[test]
fn texnouz_echo_only_cannot_acknowledge_start_stop_control_or_price() {
    for out in [
        texnouz_bluesky::start(16),
        texnouz_bluesky::stop(16),
        texnouz_bluesky::take_control(16),
        texnouz_bluesky::write_price(16, 11300).unwrap(),
    ] {
        let raw = noisy(&out);
        assert!(exchange(Protocol::TexnoUzBlueSky, true, out, vec![(0, raw)]).is_empty());
    }
}

#[test]
fn texnouz_no_echo_link_preserves_identical_stop_and_control_acknowledgements() {
    for out in [texnouz_bluesky::stop(16), texnouz_bluesky::take_control(16)] {
        let received = exchange(
            Protocol::TexnoUzBlueSky,
            false,
            out.clone(),
            vec![(0, noisy(&out))],
        );
        assert_eq!(received, out);
    }
}

#[test]
fn texnouz_echo_and_general_ack_work_together_or_across_a_silence_gap() {
    for out in [texnouz_bluesky::stop(16), texnouz_bluesky::take_control(16)] {
        let combined = [noisy(&out), out.clone()].concat();
        assert_eq!(
            exchange(
                Protocol::TexnoUzBlueSky,
                true,
                out.clone(),
                vec![(0, combined)]
            ),
            out
        );
        assert_eq!(
            exchange(
                Protocol::TexnoUzBlueSky,
                true,
                out.clone(),
                vec![(0, noisy(&out)), (70, out.clone())]
            ),
            out
        );
    }
}

#[test]
fn texnouz_retains_the_full_reply_wait_after_a_late_echo() {
    let out = texnouz_bluesky::stop(16);
    assert_eq!(
        exchange(
            Protocol::TexnoUzBlueSky,
            true,
            out.clone(),
            vec![(90, noisy(&out)), (280, out.clone())]
        ),
        out
    );
}

#[test]
fn texnouz_price_echo_does_not_hide_delayed_success_or_refusal() {
    let out = texnouz_bluesky::write_price(16, 11300).unwrap();
    for state in [0x59, 0x4E] {
        let reply = texnouz_bluesky::build_request(16, 0xB2, &[state]).unwrap();
        let received = exchange(
            Protocol::TexnoUzBlueSky,
            true,
            out.clone(),
            vec![(0, noisy(&out)), (70, reply.clone())],
        );
        assert_eq!(received, reply);
    }
}

#[test]
fn texnouz_partial_echo_and_reply_survive_multiple_read_boundaries() {
    let out = texnouz_bluesky::start(16);
    let reply = texnouz_bluesky::build_request(16, 0xC3, &[0x59]).unwrap();
    let received = exchange(
        Protocol::TexnoUzBlueSky,
        true,
        out.clone(),
        vec![
            (0, noisy(&out[..2])),
            (40, out[2..].to_vec()),
            (70, reply[..3].to_vec()),
            (40, reply[3..].to_vec()),
        ],
    );
    assert_eq!(received, reply);
}

#[test]
fn texnouz_noise_wrong_address_stale_command_and_bad_crc_do_not_hide_reply() {
    let out = texnouz_bluesky::read_status(16);
    let reply = texnouz_bluesky::build_request(16, 0xD5, &[0x88]).unwrap();
    let mut bad_crc = reply.clone();
    *bad_crc.last_mut().unwrap() ^= 1;
    let garbage = [
        noisy(&out),
        bad_crc,
        texnouz_bluesky::build_request(15, 0xD5, &[0x28]).unwrap(),
        texnouz_bluesky::build_request(16, 0xC3, &[0x59]).unwrap(),
    ]
    .concat();
    assert_eq!(
        exchange(
            Protocol::TexnoUzBlueSky,
            true,
            out,
            vec![(0, garbage), (70, reply.clone())]
        ),
        reply
    );
}

#[test]
fn texnouz_status_readings_work_with_and_without_adapter_echo() {
    let out = texnouz_bluesky::read_status(16);
    let reply = texnouz_bluesky::build_request(16, 0xD5, &[0x88]).unwrap();
    for echo in [true, false] {
        let raw = if echo {
            [out.clone(), reply.clone()].concat()
        } else {
            reply.clone()
        };
        assert_eq!(
            exchange(Protocol::TexnoUzBlueSky, echo, out.clone(), vec![(0, raw)]),
            reply
        );
    }
}

#[test]
fn other_protocols_keep_existing_echo_handling_regardless_of_texnouz_setting() {
    for protocol in [
        Protocol::Gilbarco,
        Protocol::ShelfV22,
        Protocol::Azt20,
        Protocol::WayneEuropump,
        Protocol::WayneDartV1,
        Protocol::WayneDartV2,
    ] {
        for echo in [true, false] {
            let out = vec![1, 2, 3];
            let reply = vec![4, 5, 6];
            assert_eq!(
                exchange(
                    protocol.clone(),
                    echo,
                    out.clone(),
                    vec![(0, out), (70, reply.clone())]
                ),
                reply
            );
        }
    }
}
