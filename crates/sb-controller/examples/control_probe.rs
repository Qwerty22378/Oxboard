//! Milestone D7: drive the real driver's control plane (`\\.\SoundboardControl`) from user
//! mode, through the controller's own `ControlClient`. Run elevated on the test machine.
//!
//!   control_probe list
//!   control_probe create speaker|mic|cable NAME [--id N] [--loopback]
//!   control_probe destroy ID
//!   control_probe fallback ID silence|loopback
//!   control_probe wait ID ready|gone [--seconds N]
//!   control_probe --hostile
//!
//! `--hostile` sends bad requests and checks each is refused, then creates and destroys a
//! speaker. Prints PASS/FAIL per case; exit code 1 if any failed.

#[cfg(not(windows))]
fn main() {
    eprintln!("control_probe talks to the Windows driver");
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = win::run(&args) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod win {
    use sb_controller::driver::{ControlClient, DeviceTransport, Endpoint, Transport};
    use sb_ring::control::{
        self, CreateEndpoint, EndpointId, SetFallback, ID_ANY, KIND_CABLE, KIND_MIC, KIND_SPEAKER, TEXT,
    };
    use std::time::{Duration, Instant};

    type Res<T> = Result<T, Box<dyn std::error::Error>>;

    fn client() -> Res<ControlClient> {
        Ok(ControlClient::open(Box::new(DeviceTransport::open()?))?)
    }

    fn kind_name(k: u32) -> &'static str {
        match k {
            KIND_SPEAKER => "speaker",
            KIND_MIC => "mic",
            KIND_CABLE => "cable",
            _ => "?",
        }
    }

    fn state_name(s: u32) -> &'static str {
        match s {
            control::STATE_CREATING => "creating",
            control::STATE_READY => "ready",
            control::STATE_REMOVING => "removing",
            _ => "?",
        }
    }

    fn show(e: &Endpoint) {
        println!(
            "{:>2}  {:<7} {:<8} {:<8} {:<24} {}",
            e.id,
            kind_name(e.kind),
            state_name(e.state),
            if e.loopback_fallback { "loopback" } else { "silence" },
            format!("\"{}\"", e.name),
            e.instance
        );
    }

    pub fn run(args: &[String]) -> Res<()> {
        let a: Vec<&str> = args.iter().map(String::as_str).collect();
        match a.as_slice() {
            ["--hostile"] => hostile(),
            ["list"] => {
                let mut c = client()?;
                println!("{} slots, ABI {}", c.slots(), c.info.abi_version);
                for e in c.list()? {
                    show(&e);
                }
                Ok(())
            }
            ["create", kind, name, rest @ ..] => {
                let kind = match *kind {
                    "speaker" => KIND_SPEAKER,
                    "mic" => KIND_MIC,
                    "cable" => KIND_CABLE,
                    k => return Err(format!("unknown kind {k}").into()),
                };
                let mut id = None;
                let mut loopback = false;
                let mut it = rest.iter();
                while let Some(&opt) = it.next() {
                    match opt {
                        "--id" => id = Some(it.next().ok_or("--id needs a value")?.parse()?),
                        "--loopback" => loopback = true,
                        o => return Err(format!("unknown option {o}").into()),
                    }
                }
                let got = client()?.create(id, kind, loopback, name)?;
                println!("created endpoint {got}");
                Ok(())
            }
            ["destroy", id] => {
                client()?.destroy(id.parse()?)?;
                println!("destroying endpoint {id}");
                Ok(())
            }
            ["fallback", id, mode] => {
                let loopback = match *mode {
                    "loopback" => true,
                    "silence" => false,
                    m => return Err(format!("unknown fallback {m}").into()),
                };
                client()?.set_fallback(id.parse()?, loopback)?;
                println!("endpoint {id}: {mode}");
                Ok(())
            }
            ["wait", id, what, rest @ ..] => {
                let id: u32 = id.parse()?;
                let secs = match rest {
                    ["--seconds", n] => n.parse()?,
                    _ => 10,
                };
                let mut c = client()?;
                let start = Instant::now();
                while start.elapsed() < Duration::from_secs(secs) {
                    let e = c.list()?.into_iter().find(|e| e.id == id);
                    let done = match (*what, &e) {
                        ("ready", Some(e)) => e.state == control::STATE_READY,
                        ("gone", None) => true,
                        _ => false,
                    };
                    if done {
                        println!("endpoint {id} {what} after {} ms", start.elapsed().as_millis());
                        if let Some(e) = e {
                            show(&e);
                        }
                        return Ok(());
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(format!("endpoint {id} not {what} after {secs} s").into())
            }
            _ => Err("usage: see the top of control_probe.rs".into()),
        }
    }

    fn bytes<T: Copy>(v: &T) -> Vec<u8> {
        // SAFETY: plain repr(C) ABI record.
        unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) }.to_vec()
    }

    fn name(s: &str) -> [u16; TEXT] {
        let mut n = [0; TEXT];
        control::set_text(&mut n, s);
        n
    }

    fn hostile() -> Res<()> {
        let mut t = DeviceTransport::open()?;
        let mut failed = 0;
        let mut check = |what: &str, ok: bool, detail: String| {
            println!("{} {what}{}", if ok { "PASS" } else { "FAIL" }, if ok { String::new() } else { format!(" ({detail})") });
            if !ok {
                failed += 1;
            }
        };

        // Exclusive: a second open is refused while we hold one.
        let second = DeviceTransport::open();
        check("second open is refused", second.is_err(), "it opened".into());
        drop(second);

        let mut out = vec![0u8; 64];
        let good = CreateEndpoint {
            id: ID_ANY,
            kind: KIND_SPEAKER,
            fallback: control::FALLBACK_SILENCE,
            _reserved: 0,
            name: name("Probe"),
        };
        let mut refused = |what: &str, code: u32, input: Vec<u8>, out_len: usize| {
            let r = t.ioctl(code, &input, &mut out[..out_len]);
            check(what, r.is_err(), format!("accepted: {r:?}"));
        };
        let create = control::IOCTL_SB_CREATE_ENDPOINT;
        refused("short CREATE input", create, vec![1, 2, 3], 4);
        let mut long = bytes(&good);
        long.push(0);
        refused("long CREATE input", create, long, 4);
        refused("kind 0", create, bytes(&CreateEndpoint { kind: 0, ..good }), 4);
        refused("kind 7", create, bytes(&CreateEndpoint { kind: 7, ..good }), 4);
        refused("fallback 5", create, bytes(&CreateEndpoint { fallback: 5, ..good }), 4);
        refused(
            "loopback on a speaker",
            create,
            bytes(&CreateEndpoint { fallback: control::FALLBACK_LOOPBACK, ..good }),
            4,
        );
        refused("empty name", create, bytes(&CreateEndpoint { name: [0; TEXT], ..good }), 4);
        refused("unterminated name", create, bytes(&CreateEndpoint { name: [b'a' as u16; TEXT], ..good }), 4);
        refused("control character in name", create, bytes(&CreateEndpoint { name: name("a\tb"), ..good }), 4);
        refused("slot 32 (past the end)", create, bytes(&CreateEndpoint { id: 32, ..good }), 4);
        refused("no room for the reply", create, bytes(&good), 2);
        refused("destroy a free slot", control::IOCTL_SB_DESTROY_ENDPOINT, bytes(&EndpointId { id: 31 }), 0);
        refused("destroy slot 1000", control::IOCTL_SB_DESTROY_ENDPOINT, bytes(&EndpointId { id: 1000 }), 0);
        refused(
            "fallback for a free slot",
            control::IOCTL_SB_SET_FALLBACK,
            bytes(&SetFallback { id: 31, fallback: 0 }),
            0,
        );
        refused("unknown IOCTL", 0x001D_E0FC, vec![0; 4], 0);
        refused("a stream-device IOCTL", sb_ring::ioctl::IOCTL_SB_DETACH, vec![0; 8], 0);
        refused("GET_INFO into 4 bytes", control::IOCTL_SB_GET_INFO, vec![], 4);

        // A real one: create in slot 30, busy twice, loopback refused for it, destroyed.
        let mut c = ControlClient::open(Box::new(t))?;
        let created = c.create(Some(30), KIND_SPEAKER, false, "Probe");
        check("create a speaker in slot 30", created.as_ref().is_ok_and(|id| *id == 30), format!("{created:?}"));
        let busy = c.create(Some(30), KIND_MIC, false, "Probe 2");
        check("slot 30 again is busy", busy.is_err(), format!("{busy:?}"));
        check("loopback on that speaker", c.set_fallback(30, true).is_err(), "accepted".into());
        let listed = c.list()?;
        let e = listed.iter().find(|e| e.id == 30);
        check(
            "it's listed with its name",
            e.is_some_and(|e| e.name == "Probe" && e.kind == KIND_SPEAKER),
            format!("{e:?}"),
        );
        let start = Instant::now();
        let ready = loop {
            match c.list()?.into_iter().find(|e| e.id == 30) {
                Some(e) if e.state == control::STATE_READY => break Some(e),
                _ if start.elapsed() > Duration::from_secs(10) => break None,
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        };
        check(
            "it gets ready, with an instance path",
            ready.as_ref().is_some_and(|e| e.instance.to_ascii_uppercase().starts_with(r"SOUNDBOARD\SPEAKER\")),
            format!("{ready:?}"),
        );
        check("destroy it", c.destroy(30).is_ok(), "refused".into());
        let start = Instant::now();
        let gone = loop {
            if c.list()?.iter().all(|e| e.id != 30) {
                break true;
            }
            if start.elapsed() > Duration::from_secs(10) {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        check("its slot is free again", gone, "still listed after 10 s".into());

        if failed > 0 {
            return Err(format!("{failed} case(s) failed").into());
        }
        println!("all control cases handled cleanly");
        Ok(())
    }
}
