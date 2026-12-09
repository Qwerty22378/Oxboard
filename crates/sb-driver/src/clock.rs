pub struct Clock { 
    start_qpc: i64, 
    start_pos: u64, 
    glitch: u64, 
    qpc_freq: i64, 
    bytes_per_sec: u32,
    running: bool,
}
// position_bytes(now) = start_pos - glitch + (now - start_qpc) * bytes_per_sec / freq
// next_packet_due(packet, packet_size) -> qpc


impl Clock {

    pub const fn new(qpc_freq: i64, bytes_per_sec: u32) -> Option<Self>{
        if qpc_freq <= 0 || bytes_per_sec == 0 {
            return None;
        }

        Some(Self{
            start_qpc: 0,
            start_pos: 0,
            glitch: 0,
            qpc_freq,
            bytes_per_sec,
            running: false,
        })
    }

    pub fn start(&mut self, now: i64) {
        self.start_qpc = now;
        self.running = true;
    }

    // Called on pause
    pub fn rebase(&mut self, now: i64) {
        self.start_pos = self.start_pos.saturating_add(self.elapsed_bytes(now));
        self.start_qpc = now;
        self.running = false;
    }


    pub fn reset(&mut self) {
        self.start_pos = 0;
        self.start_qpc = 0;
        self.glitch = 0;
        self.running = false;
    }

    pub fn add_glitch(&mut self, bytes: u64) {
        self.glitch = self.glitch.saturating_add(bytes);
    }

    pub fn bytes_per_sec(&self) -> u32 {
        self.bytes_per_sec
    }

    pub fn qpc_freq(&self) -> i64 {
        self.qpc_freq
    }

    pub fn position_bytes(&self, now: i64) -> u64 {
        self.start_pos
            .saturating_add(self.elapsed_bytes(now))
            .saturating_sub(self.glitch)
    }

    /// When packet `packet` ends: the QPC time the position reaches its last byte.
    pub fn next_packet_due(&self, packet: u64, packet_size: u32) -> i64 {
        self.boundary_qpc(packet as u128 + 1, packet_size)
    }

    /// When packet `packet` starts (= when packet `packet - 1` ends). Capture reports
    /// this for the newest full packet (GetCapturePacket's QPCPacketStart).
    pub fn packet_start(&self, packet: u64, packet_size: u32) -> i64 {
        self.boundary_qpc(packet as u128, packet_size)
    }

    /// The QPC time the position reaches `packets * packet_size` bytes; `start_qpc` if
    /// it already had at the last start.
    fn boundary_qpc(&self, packets: u128, packet_size: u32) -> i64 {
        let target = packets * packet_size as u128 + self.glitch as u128;
        let base = self.start_pos as u128;
        
        if target <= base { return self.start_qpc; }

        let bytes = target - base;

        let ticks = (bytes * self.qpc_freq as u128).div_ceil(self.bytes_per_sec as u128);

        let ticks = i64::try_from(ticks).unwrap_or(i64::MAX);
        self.start_qpc.saturating_add(ticks)
    }



    fn elapsed_bytes(&self, now: i64) -> u64 {
        if !self.running { return 0; }

        let ticks = now.saturating_sub(self.start_qpc);
        if ticks <= 0 {
            return 0;
        }
        let bytes = ticks as u128 * self.bytes_per_sec as u128 / self.qpc_freq as u128;
        u64::try_from(bytes).unwrap_or(u64::MAX)
    }


}


#[cfg(test)]
mod tests {
    use super::*;

    const QPC: i64 = 10_000_000; // typical 10 MHz QPC
    const BPS: u32 = 48_000 * 4; // 48 kHz, 16-bit stereo
    const PKT: u32 = 1920; // 480 frames

    fn clock() -> Clock {
        Clock::new(QPC, BPS).unwrap()
    }

    #[test]
    fn rejects_zero_rates() {
        assert!(Clock::new(0, BPS).is_none());
        assert!(Clock::new(-1, BPS).is_none());
        assert!(Clock::new(QPC, 0).is_none());
    }

    #[test]
    fn position_is_linear() {
        let mut c = clock();
        c.start(1_000);
        assert_eq!(c.position_bytes(1_000), 0);
        assert_eq!(c.position_bytes(1_000 + QPC), BPS as u64); // 1 s
        assert_eq!(c.position_bytes(1_000 + QPC / 100), 1920); // 10 ms = one packet
    }

    #[test]
    fn time_before_start_is_zero() {
        let mut c = clock();
        c.start(5_000);
        assert_eq!(c.position_bytes(0), 0);
        assert_eq!(c.position_bytes(i64::MIN), 0);
    }

    #[test]
    fn no_overflow_after_a_year() {
        // 7.1 channels, 32-bit, 192 kHz: ~6 MB/s. ticks*bps overflows i64 in ~25 min.
        let bps: u32 = 192_000 * 8 * 4;
        let mut c = Clock::new(QPC, bps).unwrap();
        c.start(0);
        let secs: i64 = 365 * 24 * 3600;
        assert_eq!(c.position_bytes(secs * QPC), secs as u64 * bps as u64);
    }

    #[test]
    fn glitch_subtracts_and_saturates() {
        let mut c = clock();
        c.start(0);
        c.add_glitch(100);
        assert_eq!(c.position_bytes(QPC), BPS as u64 - 100);
        assert_eq!(c.position_bytes(0), 0); // would be -100
    }

    #[test]
    fn rebase_freezes_during_pause() {
        let mut c = clock();
        c.start(0);
        c.rebase(QPC); // pause after 1 s
        let paused_at = c.position_bytes(QPC);
        // ... stream paused for 5 s: the position must not move ...
        assert_eq!(c.position_bytes(3 * QPC), paused_at);
        c.start(6 * QPC); // resume
        assert_eq!(c.position_bytes(6 * QPC), paused_at);
        assert_eq!(c.position_bytes(7 * QPC), 2 * BPS as u64);
    }

    #[test]
    fn packet_due_is_exact_boundary() {
        let mut c = clock();
        c.start(123_456);
        for n in 0..1000u64 {
            let due = c.next_packet_due(n, PKT);
            let target = (n + 1) * PKT as u64;
            assert!(c.position_bytes(due) >= target, "packet {n} not complete at due");
            assert!(c.position_bytes(due - 1) < target, "packet {n} due too late");
        }
        assert_eq!(c.next_packet_due(0, PKT), 123_456 + QPC / 100);
    }

    #[test]
    fn packet_due_rounds_up_with_odd_rates() {
        // 44.1 kHz and a non-round QPC: ticks per byte is not an integer.
        let mut c = Clock::new(3_579_545, 44_100 * 4).unwrap();
        c.start(-42);
        for n in 0..10_000u64 {
            let due = c.next_packet_due(n, 1764);
            let target = (n + 1) * 1764;
            assert!(c.position_bytes(due) >= target);
            assert!(c.position_bytes(due - 1) < target);
        }
    }

    #[test]
    fn packet_due_accounts_for_glitch_and_rebase() {
        let mut c = clock();
        c.start(0);
        c.add_glitch(PKT as u64); // lost one packet's worth
        c.rebase(QPC / 2); // pause...
        c.start(QPC / 2);  // ...and resume at once: the due times continue from there
        let due = c.next_packet_due(100, PKT);
        assert!(c.position_bytes(due) >= 101 * PKT as u64);
        assert!(c.position_bytes(due - 1) < 101 * PKT as u64);
        // Already-reached packets are due "now" (start_qpc).
        assert_eq!(c.next_packet_due(0, PKT), QPC / 2);
    }

    #[test]
    fn packet_start_is_previous_end() {
        let mut c = clock();
        c.start(1_000);
        assert_eq!(c.packet_start(0, PKT), 1_000);
        for n in 1..100u64 {
            assert_eq!(c.packet_start(n, PKT), c.next_packet_due(n - 1, PKT));
        }
    }
}

