//! Milestone D6: exercise the real driver's data plane (`\\.\SoundboardStream`) from user mode.
//! Run elevated on the test machine, with these endpoints created first (nothing exists at
//! boot since D7): 0 = speaker, 1 = mic, 2 = cable, e.g. with `tools/vm/control-probe.sh
//! create speaker S --id 0`, `... mic M --id 1`, `... cable C --id 2`.
//!
//!   driver_probe [--from ID] [--to ID] [--seconds N] [--tamper] [--abandon]
//!   driver_probe --hostile
//!
//! - `--from ID`: attach the apps → engine half of endpoint ID through `IoctlDriver` and
//!   print, every second, the frames the driver delivered and their peak. Play something
//!   into the endpoint meanwhile.
//! - `--to ID`: attach the engine → apps half and feed it a 440 Hz tone (amplitude 0.5),
//!   keeping two periods queued; prints the frames the driver consumed. Record the endpoint
//!   meanwhile (from an interactive session: session 0 gets silence).
//! - `--tamper`: after 3 s, scribble over both rings' headers and indices. The driver must
//!   keep running (silence or dropped frames, never a bugcheck).
//! - `--abandon`: exit without detaching, as a crashed engine would. The driver must end
//!   the attachments when the handle closes.
//! - `--hostile`: send bad requests and check each is refused, plus the cancel and detach
//!   paths. Prints PASS/FAIL per case; exit code 1 if any failed.

#[cfg(not(windows))]
fn main() {
    eprintln!("driver_probe talks to the Windows driver");
}

#[cfg(windows)]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let r = if args.iter().any(|a| a == "--hostile") {
        win::hostile()
    } else {
        win::run(&args)
    };
    if let Err(e) = r {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(windows)]
mod win {
    use sb_engine::backend::driver::{DriverLink, SharedRing, Wake};
    use sb_engine::backend::driver_ioctl::IoctlDriver;
    use sb_ring::ioctl::{
        AttachBuffer, Detach, Direction, IOCTL_SB_ATTACH_BUFFER, IOCTL_SB_DETACH, PERIOD_FRAMES, STREAM_PATH,
    };
    use sb_ring::{Consumer, Frame, Header, Producer};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::{CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, HANDLE, WIN32_ERROR};
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE, OPEN_EXISTING,
    };
    use windows::Win32::System::IO::{CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::Foundation::WAIT_OBJECT_0;
    use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
    use windows::core::HSTRING;

    type Res<T> = Result<T, Box<dyn std::error::Error>>;

    const SHARED_FRAMES: u32 = 4800;

    pub fn run(args: &[String]) -> Res<()> {
        let mut from = None;
        let mut to = None;
        let mut seconds = 10u64;
        let (mut tamper, mut abandon) = (false, false);
        let mut it = args.iter();
        while let Some(a) = it.next() {
            let mut num = || -> Res<u64> { Ok(it.next().ok_or(format!("{a} needs a value"))?.parse()?) };
            match a.as_str() {
                "--from" => from = Some(num()? as u32),
                "--to" => to = Some(num()? as u32),
                "--seconds" => seconds = num()?,
                "--tamper" => tamper = true,
                "--abandon" => abandon = true,
                _ => return Err(format!("unknown argument {a}").into()),
            }
        }
        if from.is_none() && to.is_none() {
            return Err("nothing to do: --from ID and/or --to ID (or --hostile)".into());
        }

        let mut link = IoctlDriver::open()?;
        let mut halves: Vec<(Direction, Arc<SharedRing>, Arc<dyn Wake>, u32)> = Vec::new();
        for (id, dir) in [(from, Direction::FromApps), (to, Direction::ToApps)] {
            let Some(id) = id else { continue };
            let ring = Arc::new(SharedRing::new(SHARED_FRAMES)?);
            let wake = link.new_wake()?;
            let info = link.attach(id, dir, ring.clone(), wake.clone())?;
            println!("attached endpoint {id} {dir:?} (period {} frames)", info.period_frames);
            halves.push((dir, ring, wake, id));
        }

        // One thread per half, woken by the driver's event.
        let start = Instant::now();
        let deadline = start + Duration::from_secs(seconds);
        let threads: Vec<_> = halves
            .iter()
            .map(|(dir, ring, wake, id)| {
                let (dir, ring, wake, id) = (*dir, ring.clone(), wake.clone(), *id);
                std::thread::spawn(move || pump(id, dir, &ring, &*wake, start, deadline, tamper))
            })
            .collect();
        for t in threads {
            let _ = t.join();
        }

        if abandon {
            println!("abandoning: exiting without DETACH (the driver must clean up on close)");
            std::process::exit(0);
        }
        for (dir, _, _, id) in &halves {
            link.detach(*id, *dir);
            println!("detached endpoint {id} {dir:?}");
        }
        for (id, dir, why) in link.lost() {
            println!("lost: endpoint {id} {dir:?}: {why}");
        }
        Ok(())
    }

    fn pump(id: u32, dir: Direction, ring: &SharedRing, wake: &dyn Wake, start: Instant, deadline: Instant, tamper: bool) {
        let mut next_report = start + Duration::from_secs(1);
        let mut tampered = false;
        let (mut wakes, mut frames, mut peak) = (0u64, 0u64, 0f32);
        let mut buf = vec![[0.0f32; 2]; 2048];
        let (mut consumer, mut producer) = match dir {
            Direction::FromApps => (Some(Consumer::new(ring.layout())), None),
            Direction::ToApps => (None, Some(Producer::new(ring.layout()))),
        };
        let mut phase = 0f64;
        let mut written = 0u64;
        let queue = 2 * PERIOD_FRAMES as usize;
        while Instant::now() < deadline {
            if wake.wait(Duration::from_millis(200)) {
                wakes += 1;
            }
            if let Some(c) = consumer.as_mut() {
                loop {
                    let n = c.read(&mut buf);
                    if n == 0 {
                        break;
                    }
                    frames += n as u64;
                    peak = buf[..n].iter().flatten().fold(peak, |p, s| p.max(s.abs()));
                }
            }
            if let Some(p) = producer.as_mut() {
                let n = queue.saturating_sub(p.fill()).min(buf.len());
                for f in &mut buf[..n] {
                    let v = (0.5 * (phase * std::f64::consts::TAU).sin()) as f32;
                    *f = [v, v];
                    phase = (phase + 440.0 / 48_000.0).fract();
                }
                written += p.write(&buf[..n]) as u64;
            }
            if tamper && !tampered && start.elapsed() > Duration::from_secs(3) {
                scribble(ring);
                tampered = true;
                println!("endpoint {id} {dir:?}: header and indices scribbled over");
            }
            if Instant::now() >= next_report {
                let (over, under) = ring.layout().counters();
                match dir {
                    Direction::FromApps => println!(
                        "endpoint {id} FromApps: {wakes:>3} wakes, {frames:>6} frames/s from apps, peak {peak:.3}, overruns {over}"
                    ),
                    Direction::ToApps => {
                        let consumed = written - producer.as_ref().map_or(0, |p| p.fill() as u64);
                        println!(
                            "endpoint {id} ToApps:   {wakes:>3} wakes, {consumed:>6} frames consumed by the driver (total), underruns {under}"
                        )
                    }
                }
                wakes = 0;
                frames = 0;
                peak = 0.0;
                next_report += Duration::from_secs(1);
            }
        }
    }

    /// What a hostile or buggy engine could do: rewrite the header and both indices.
    fn scribble(ring: &SharedRing) {
        let (ptr, _) = ring.raw();
        // SAFETY: the ring is ours and alive; Header is all atomics.
        let h = unsafe { &*(ptr as *const Header) };
        h.magic.store(0xDEAD_BEEF, Ordering::Relaxed);
        h.capacity_frames.store(1, Ordering::Relaxed);
        h.write_index.store(u64::MAX / 3, Ordering::Relaxed);
        h.read_index.store(12_345, Ordering::Relaxed);
    }

    // ---- --hostile: raw requests ----

    struct Handle(HANDLE);
    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: owned, closed once.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    fn open() -> windows::core::Result<Handle> {
        let path = HSTRING::from(STREAM_PATH);
        // SAFETY: plain open.
        let h = unsafe {
            CreateFileW(
                &path,
                (GENERIC_READ | GENERIC_WRITE).0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(FILE_FLAG_OVERLAPPED.0),
                None,
            )
        }?;
        Ok(Handle(h))
    }

    fn event() -> Handle {
        // SAFETY: plain event creation.
        Handle(unsafe { CreateEventW(None, false, false, None) }.expect("CreateEventW"))
    }

    /// An issued request: pending, or completed with a Win32 error code (0 = success).
    struct Issued {
        ov: Box<OVERLAPPED>,
        _done: Handle,
        pending: bool,
        code: u32,
    }

    fn issue(dev: &Handle, code: u32, input: &[u8], out: Option<(*mut u8, usize)>) -> Issued {
        // SAFETY: plain manual-reset event.
        let done = Handle(unsafe { CreateEventW(None, true, false, None) }.expect("CreateEventW"));
        let mut ov = Box::new(OVERLAPPED {
            hEvent: done.0,
            ..Default::default()
        });
        let (out_ptr, out_len) = out.map_or((None, 0), |(p, l)| (Some(p.cast()), l as u32));
        // SAFETY: buffers and the OVERLAPPED outlive the request (the caller keeps `Issued`
        // and the ring until it completes).
        let r = unsafe {
            DeviceIoControl(
                dev.0,
                code,
                (!input.is_empty()).then_some(input.as_ptr().cast()),
                input.len() as u32,
                out_ptr,
                out_len,
                None,
                Some(&mut *ov),
            )
        };
        match r {
            Ok(()) => Issued { ov, _done: done, pending: false, code: 0 },
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                // WDF pends every request that goes through EvtIoInCallerContext, so a refusal
                // can come back as "pending" too, already completed. Look before believing it.
                // SAFETY: `done` is the request's live completion event.
                if unsafe { WaitForSingleObject(done.0, 0) } == WAIT_OBJECT_0 {
                    let mut i = Issued { ov, _done: done, pending: true, code: 0 };
                    i.code = wait(dev, &i);
                    i.pending = false;
                    i
                } else {
                    Issued { ov, _done: done, pending: true, code: 0 }
                }
            }
            Err(e) => Issued {
                ov,
                _done: done,
                pending: false,
                code: WIN32_ERROR::from_error(&e).map_or(u32::MAX, |w| w.0),
            },
        }
    }

    /// Wait for a pending request; its Win32 completion code.
    fn wait(dev: &Handle, i: &Issued) -> u32 {
        let mut n = 0;
        // SAFETY: the OVERLAPPED is that of a request on `dev`.
        match unsafe { GetOverlappedResult(dev.0, &*i.ov, &mut n, true) } {
            Ok(()) => 0,
            Err(e) => WIN32_ERROR::from_error(&e).map_or(u32::MAX, |w| w.0),
        }
    }

    fn bytes<T: Copy>(v: &T) -> Vec<u8> {
        // SAFETY: plain repr(C) ABI struct.
        unsafe { std::slice::from_raw_parts((v as *const T).cast::<u8>(), size_of::<T>()) }.to_vec()
    }

    fn attach_req(id: u32, dir: u32, ev: &Handle) -> Vec<u8> {
        bytes(&AttachBuffer {
            endpoint_id: id,
            direction: dir,
            event: ev.0.0 as usize as u64,
        })
    }

    const ERROR_INVALID_FUNCTION: u32 = 1;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const ERROR_INVALID_HANDLE: u32 = 6;
    const ERROR_INVALID_PARAMETER: u32 = 87;
    const ERROR_BUSY: u32 = 170;
    const ERROR_OPERATION_ABORTED: u32 = 995;
    const ERROR_NOT_FOUND: u32 = 1168;

    pub fn hostile() -> Res<()> {
        let dev = open()?;
        let ev = event();
        let mut failed = 0;
        let mut check = |name: &str, ok: bool, detail: String| {
            println!("{} {name}{}", if ok { "PASS" } else { "FAIL" }, if ok { String::new() } else { format!(" ({detail})") });
            if !ok {
                failed += 1;
            }
        };
        let refused = |i: &Issued, want: &[u32]| (!i.pending && want.contains(&i.code), format!("pending {} code {}", i.pending, i.code));

        // Exclusive: a second open is refused while we hold one.
        let second = open();
        check(
            "second open is refused",
            matches!(&second, Err(e) if WIN32_ERROR::from_error(e).map(|w| w.0) == Some(ERROR_ACCESS_DENIED)),
            format!("{:?}", second.as_ref().err()),
        );
        drop(second);

        let ring = SharedRing::new(SHARED_FRAMES)?;
        let (ptr, len) = ring.raw();
        let good_out = Some((ptr, len));

        let i = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(31, 1, &ev), good_out);
        let (ok, d) = refused(&i, &[ERROR_NOT_FOUND]);
        check("unknown endpoint 31", ok, d);
        let i = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(99, 1, &ev), good_out);
        let (ok, d) = refused(&i, &[ERROR_NOT_FOUND]);
        check("endpoint 99 (past the table)", ok, d);
        let i = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(2, 7, &ev), good_out);
        let (ok, d) = refused(&i, &[ERROR_INVALID_PARAMETER]);
        check("direction 7", ok, d);
        let i = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(0, 2, &ev), good_out);
        let (ok, d) = refused(&i, &[ERROR_INVALID_PARAMETER]);
        check("speaker has no ToApps half", ok, d);
        let i = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(1, 1, &ev), good_out);
        let (ok, d) = refused(&i, &[ERROR_INVALID_PARAMETER]);
        check("mic has no FromApps half", ok, d);

        let bad_ev = bytes(&AttachBuffer { endpoint_id: 2, direction: 1, event: 0x1234 });
        let i = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &bad_ev, good_out);
        let (ok, d) = refused(&i, &[ERROR_INVALID_HANDLE]);
        check("bogus event handle", ok, d);
        let not_event = bytes(&AttachBuffer { endpoint_id: 2, direction: 1, event: dev.0.0 as usize as u64 });
        let i = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &not_event, good_out);
        let (ok, d) = refused(&i, &[ERROR_INVALID_HANDLE]);
        check("a file handle as the event", ok, d);

        let i = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(2, 1, &ev), Some((ptr, len - 8)));
        let (ok, d) = refused(&i, &[ERROR_INVALID_PARAMETER]);
        check("ring length mismatch", ok, d);
        let i = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(2, 1, &ev), None);
        check("no ring (no output buffer)", !i.pending && i.code != 0, format!("pending {} code {}", i.pending, i.code));
        let i = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(2, 1, &ev)[..8], good_out);
        check("short input", !i.pending && i.code != 0, format!("pending {} code {}", i.pending, i.code));
        {
            let bad = SharedRing::new(SHARED_FRAMES)?;
            let (bp, bl) = bad.raw();
            // SAFETY: our own ring; overwrite the magic.
            unsafe { (*(bp as *const Header)).magic.store(0, Ordering::Relaxed) };
            let i = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(2, 1, &ev), Some((bp, bl)));
            let (ok, d) = refused(&i, &[ERROR_INVALID_PARAMETER]);
            check("bad magic", ok, d);
        }

        // A good attach is held; a second one on the same half is busy; cancel ends the first.
        let first = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(2, 1, &ev), good_out);
        check("good attach is held (pending)", first.pending, format!("code {}", first.code));
        let ring2 = SharedRing::new(SHARED_FRAMES)?;
        let (p2, l2) = ring2.raw();
        let busy = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(2, 1, &ev), Some((p2, l2)));
        let (ok, d) = refused(&busy, &[ERROR_BUSY]);
        check("same half twice is busy", ok, d);
        let other_half = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(2, 2, &ev), Some((p2, l2)));
        check("the cable's other half attaches too", other_half.pending, format!("code {}", other_half.code));
        if first.pending {
            // SAFETY: the OVERLAPPED of a request on `dev`.
            unsafe {
                let _ = CancelIoEx(dev.0, Some(&*first.ov));
            }
            let code = wait(&dev, &first);
            check("CancelIoEx ends it (aborted)", code == ERROR_OPERATION_ABORTED, format!("code {code}"));
        }
        if other_half.pending {
            let d = issue(&dev, IOCTL_SB_DETACH, &bytes(&Detach { endpoint_id: 2, direction: 2 }), None);
            let dcode = if d.pending { wait(&dev, &d) } else { d.code };
            let acode = wait(&dev, &other_half);
            check("DETACH succeeds", dcode == 0, format!("code {dcode}"));
            check("... and completes the held attach with success", acode == 0, format!("code {acode}"));
        }
        let d = issue(&dev, IOCTL_SB_DETACH, &bytes(&Detach { endpoint_id: 2, direction: 1 }), None);
        let dcode = if d.pending { wait(&dev, &d) } else { d.code };
        check("DETACH of nothing is not found", dcode == ERROR_NOT_FOUND, format!("code {dcode}"));
        let u = issue(&dev, 0x001D_E0FC, &[0u8; 4], None);
        let ucode = if u.pending { wait(&dev, &u) } else { u.code };
        check("unknown IOCTL is refused", ucode == ERROR_INVALID_FUNCTION, format!("code {ucode}"));

        // Closing the handle with an attachment held (the process lives on): the driver's
        // EvtFileCleanup must end it, or the pages would stay locked until the process exits.
        let held = issue(&dev, IOCTL_SB_ATTACH_BUFFER, &attach_req(2, 1, &ev), good_out);
        check("attach before closing the handle", held.pending, format!("code {}", held.code));
        drop(dev);
        // SAFETY: the request's completion event is still ours (`held` owns it).
        let ended = unsafe { WaitForSingleObject(held._done.0, 3000) } == WAIT_OBJECT_0;
        check("closing the handle ends the attachment", ended, "still pending 3 s after close".into());
        if !ended {
            std::mem::forget(ring); // the driver may still have it locked: don't free it
        }

        drop(ring2);
        if failed > 0 {
            return Err(format!("{failed} case(s) failed").into());
        }
        println!("all hostile cases refused cleanly");
        Ok(())
    }

    // Keep `Frame` referenced for readers of the buffer type above.
    #[allow(dead_code)]
    type _F = Frame;
}
