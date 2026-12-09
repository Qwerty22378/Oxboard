# Runs on sb-target (copied and started by tools/vm/audio-test.sh). WASAPI shared mode:
# records a capture endpoint, optionally while playing a 440 Hz tone (amplitude 0.5) into a
# render endpoint, and prints once per 500 ms: frames captured, peak level, and how many
# 10 ms blocks were silent. Endpoints are found by friendly name (wildcards allowed).
#   audio-test.ps1 -Capture 'Microphone (Soundboard Cable)' [-Render 'Speakers (Soundboard Cable)']
#                  [-Seconds 8] [-ToneFrom 2] [-ToneTo 6]
param([Parameter(Mandatory)][string]$Capture, [string]$Render = '', [double]$Seconds = 8,
      [double]$ToneFrom = 2, [double]$ToneTo = 6)

function Get-EndpointId([string]$name) {
    $d = @(Get-PnpDevice -Class AudioEndpoint -PresentOnly | Where-Object FriendlyName -like $name)
    if ($d.Count -ne 1) { throw "expected one present endpoint named '$name', found $($d.Count)" }
    # SWD\MMDEVAPI\{0.0.x.00000000}.{guid} -> the MMDevice ID
    return $d[0].InstanceId.Substring('SWD\MMDEVAPI\'.Length)
}

Add-Type -Language CSharp -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Threading;

[ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")] class MMDeviceEnumeratorCo {}

[Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDeviceEnumerator {
    [PreserveSig] int EnumAudioEndpoints(int flow, int mask, out IntPtr devices);
    [PreserveSig] int GetDefaultAudioEndpoint(int flow, int role, out IMMDevice device);
    [PreserveSig] int GetDevice([MarshalAs(UnmanagedType.LPWStr)] string id, out IMMDevice device);
}

[Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDevice {
    [PreserveSig] int Activate(ref Guid iid, int clsCtx, IntPtr p, [MarshalAs(UnmanagedType.IUnknown)] out object o);
}

[Guid("1CB9AD4C-DBFA-4c32-B178-C2F568A703B2"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAudioClient {
    [PreserveSig] int Initialize(int shareMode, int flags, long bufferDuration, long period, IntPtr format, IntPtr session);
    [PreserveSig] int GetBufferSize(out uint frames);
    [PreserveSig] int GetStreamLatency(out long latency);
    [PreserveSig] int GetCurrentPadding(out uint frames);
    [PreserveSig] int IsFormatSupported(int shareMode, IntPtr format, out IntPtr closest);
    [PreserveSig] int GetMixFormat(out IntPtr format);
    [PreserveSig] int GetDevicePeriod(out long def, out long min);
    [PreserveSig] int Start();
    [PreserveSig] int Stop();
    [PreserveSig] int Reset();
    [PreserveSig] int SetEventHandle(IntPtr h);
    [PreserveSig] int GetService(ref Guid iid, [MarshalAs(UnmanagedType.IUnknown)] out object o);
}

[Guid("F294ACFC-3146-4483-A7BF-ADDCA7C260E2"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAudioRenderClient {
    [PreserveSig] int GetBuffer(uint frames, out IntPtr data);
    [PreserveSig] int ReleaseBuffer(uint frames, int flags);
}

[Guid("C8ADBD64-E71E-48a0-A4DE-185C395CD317"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAudioCaptureClient {
    [PreserveSig] int GetBuffer(out IntPtr data, out uint frames, out uint flags, out ulong devPos, out ulong qpcPos);
    [PreserveSig] int ReleaseBuffer(uint frames);
    [PreserveSig] int GetNextPacketSize(out uint frames);
}

[Guid("5CDF2C82-841E-4546-9722-0CF74078229A"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAudioEndpointVolume {
    [PreserveSig] int RegisterControlChangeNotify(IntPtr n);
    [PreserveSig] int UnregisterControlChangeNotify(IntPtr n);
    [PreserveSig] int GetChannelCount(out uint n);
    [PreserveSig] int SetMasterVolumeLevel(float db, ref Guid ctx);
    [PreserveSig] int SetMasterVolumeLevelScalar(float v, ref Guid ctx);
    [PreserveSig] int GetMasterVolumeLevel(out float db);
    [PreserveSig] int GetMasterVolumeLevelScalar(out float v);
    [PreserveSig] int SetChannelVolumeLevel(uint ch, float db, ref Guid ctx);
    [PreserveSig] int SetChannelVolumeLevelScalar(uint ch, float v, ref Guid ctx);
    [PreserveSig] int GetChannelVolumeLevel(uint ch, out float db);
    [PreserveSig] int GetChannelVolumeLevelScalar(uint ch, out float v);
    [PreserveSig] int SetMute([MarshalAs(UnmanagedType.Bool)] bool mute, ref Guid ctx);
    [PreserveSig] int GetMute([MarshalAs(UnmanagedType.Bool)] out bool mute);
}

public static class AudioTest {
    public static string Volume(string id) {
        var en = (IMMDeviceEnumerator)new MMDeviceEnumeratorCo();
        IMMDevice dev;
        Check(en.GetDevice(id, out dev), "GetDevice");
        object o; Guid iid = typeof(IAudioEndpointVolume).GUID;
        Check(dev.Activate(ref iid, 23, IntPtr.Zero, out o), "Activate(volume)");
        var vol = (IAudioEndpointVolume)o;
        float v; bool m;
        vol.GetMasterVolumeLevelScalar(out v);
        vol.GetMute(out m);
        return string.Format("volume {0:P0}{1}", v, m ? ", MUTED" : "");
    }

    static IAudioClient Open(string id, out int channels, out int rate) {
        var en = (IMMDeviceEnumerator)new MMDeviceEnumeratorCo();
        IMMDevice dev;
        Check(en.GetDevice(id, out dev), "GetDevice");
        object o; Guid iid = typeof(IAudioClient).GUID;
        Check(dev.Activate(ref iid, 23, IntPtr.Zero, out o), "Activate");
        var client = (IAudioClient)o;
        IntPtr fmt; Check(client.GetMixFormat(out fmt), "GetMixFormat");
        channels = Marshal.ReadInt16(fmt, 2);
        rate = Marshal.ReadInt32(fmt, 4);
        int bits = Marshal.ReadInt16(fmt, 14);
        if (bits != 32) throw new Exception("mix format isn't float32 (" + bits + " bits)");
        Check(client.Initialize(0, 0, 200000, 0, fmt, IntPtr.Zero), "Initialize");   // shared, 20 ms
        return client;
    }

    static void Check(int hr, string what) {
        if (hr != 0) throw new Exception(string.Format("{0}: 0x{1:X8}", what, hr));
    }

    static volatile bool stop;

    static void Play(string id, double from, double to, DateTime t0) {
        int ch, rate;
        var client = Open(id, out ch, out rate);
        uint size; client.GetBufferSize(out size);
        object o; Guid iid = typeof(IAudioRenderClient).GUID;
        Check(client.GetService(ref iid, out o), "GetService(render)");
        var render = (IAudioRenderClient)o;
        Check(client.Start(), "Start(render)");
        long n = 0;
        var buf = new float[size * ch];
        while (!stop) {
            uint pad; Check(client.GetCurrentPadding(out pad), "GetCurrentPadding");
            uint frames = size - pad;
            if (frames > 0) {
                IntPtr data; Check(render.GetBuffer(frames, out data), "GetBuffer(render)");
                double t = (DateTime.Now - t0).TotalSeconds;
                bool on = t >= from && t < to;
                for (uint f = 0; f < frames; f++, n++) {
                    float v = on ? (float)(0.5 * Math.Sin(2 * Math.PI * 440 * n / rate)) : 0f;
                    for (int c = 0; c < ch; c++) buf[f * ch + c] = v;
                }
                Marshal.Copy(buf, 0, data, (int)(frames * ch));
                Check(render.ReleaseBuffer(frames, 0), "ReleaseBuffer(render)");
            }
            Thread.Sleep(3);
        }
        client.Stop();
    }

    public static void Run(string captureId, string renderId, double seconds, double from, double to, Action<string> log) {
        var t0 = DateTime.Now;
        Thread player = null;
        Exception playErr = null;
        if (renderId.Length > 0) {
            player = new Thread(() => { try { Play(renderId, from, to, t0); } catch (Exception e) { playErr = e; } });
            player.Start();
        }

        int ch, rate;
        var client = Open(captureId, out ch, out rate);
        object o; Guid iid = typeof(IAudioCaptureClient).GUID;
        Check(client.GetService(ref iid, out o), "GetService(capture)");
        var cap = (IAudioCaptureClient)o;
        Check(client.Start(), "Start(capture)");

        int block = rate / 100;          // 10 ms of frames
        long frames = 0, inBlock = 0, silentBlocks = 0, blocks = 0, flaggedSilent = 0;
        float peak = 0, blockPeak = 0;
        double nextReport = 0.5;
        var tmp = new float[0];
        while (true) {
            double t = (DateTime.Now - t0).TotalSeconds;
            if (t >= nextReport) {
                log(string.Format("{0,5:N1}s  frames {1,6}  peak {2:N3}  silent 10ms blocks {3,2}/{4,-2}  SILENT-flagged buffers {6,2}{5}",
                    nextReport, frames, peak, silentBlocks, blocks,
                    player == null ? "" : (t > from && t <= to + 0.2 ? "  (tone on)" : "  (tone off)"), flaggedSilent));
                frames = 0; peak = 0; silentBlocks = 0; blocks = 0; flaggedSilent = 0;
                nextReport += 0.5;
                if (nextReport > seconds + 0.01) break;
            }
            uint next; Check(cap.GetNextPacketSize(out next), "GetNextPacketSize");
            while (next > 0) {
                IntPtr data; uint n, flags; ulong dp, qp;
                Check(cap.GetBuffer(out data, out n, out flags, out dp, out qp), "GetBuffer(capture)");
                int count = (int)(n * ch);
                if (tmp.Length < count) tmp = new float[count];
                if ((flags & 2) != 0) { flaggedSilent++; Array.Clear(tmp, 0, count); } else Marshal.Copy(data, tmp, 0, count);   // 2 = SILENT
                for (int f = 0; f < n; f++) {
                    float v = 0;
                    for (int c = 0; c < ch; c++) v = Math.Max(v, Math.Abs(tmp[f * ch + c]));
                    peak = Math.Max(peak, v); blockPeak = Math.Max(blockPeak, v);
                    if (++inBlock == block) { blocks++; if (blockPeak < 0.01f) silentBlocks++; inBlock = 0; blockPeak = 0; }
                }
                frames += n;
                Check(cap.ReleaseBuffer(n), "ReleaseBuffer(capture)");
                Check(cap.GetNextPacketSize(out next), "GetNextPacketSize");
            }
            Thread.Sleep(3);
        }
        client.Stop();
        stop = true;
        if (player != null) player.Join();
        if (playErr != null) throw playErr;
    }
}
'@

$captureId = Get-EndpointId $Capture
$renderId = if ($Render) { Get-EndpointId $Render } else { '' }
"capture: $Capture ($([AudioTest]::Volume($captureId)))"
if ($Render) { "render:  $Render ($([AudioTest]::Volume($renderId))), tone ${ToneFrom}s-${ToneTo}s" }
[AudioTest]::Run($captureId, $renderId, $Seconds, $ToneFrom, $ToneTo, [Action[string]]{ param($s) [Console]::WriteLine($s) })  # Write-Output from a C# callback is lost
