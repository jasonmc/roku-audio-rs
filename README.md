# roku-audio

Low-latency, low-CPU Rust daemon implementing Roku Private Listening (ECP-2 WebSocket + UDP Opus RTP/RTCP) and streaming audio directly into PipeWire — no Python, no GStreamer, no PulseAudio.

## Features

- **ECP-2 Control Session** (`ws://<roku_ip>:8060/ecp-session`) with `Origin: Android`, subprotocol `ecp-2`, SHA-1/Base64 challenge-response auth, optional SSDP `roku:ecp` discovery, and automatic reconnect loop.
- **Roku RTP/RTCP Handshake**: receives Opus RTP on UDP `6970`, sends RTCP (`VDLY` / `CVER` / periodic `RR` / graceful `BYE`) from source port `6970` to `<roku_ip>:5150`, and receives `XDLY` / `NCLI` on UDP `6971`.
- **Jitter Buffer + Opus FEC/PLC**: sequence-numbered reordering buffer (`--jitter-ms`, default `60` ms) with libopus in-band FEC when `N+1` is buffered and PLC fallback.
- **Native PipeWire Output + Clock Drift Lock**: lock-free SPSC ring buffer feeding a `PW_STREAM_FLAG_RT_PROCESS` stream, with a gentle PI controller adjusting `SPA_PROP_rate` to lock Roku's sender clock to the local DAC crystal with zero xruns. Automatically tears down the PipeWire stream when RTP stops so the DAC suspends.

## CLI Usage

```sh
roku-audio \
  --roku-ip 192.168.1.50 \
  --sync-delay-ms 120 \
  --jitter-ms 60 \
  --debug

# Multiroom convenience alias (--target-object kodi_multiroom)
roku-audio -m

# Custom PipeWire target node & disable reconnect
roku-audio --target-object my_dac_sink --no-reconnect
```

## Nix Flake

Targets `aarch64-linux` (Raspberry Pi) and `x86_64-linux`:

```sh
nix build .#packages.aarch64-linux.default
nix build .#packages.x86_64-linux.default
nix build .#checks.x86_64-linux.default
```

### NixOS Module

```nix
{
  inputs.roku-audio.url = "path:/path/to/roku-audio-rs";

  outputs = { self, nixpkgs, roku-audio, ... }: {
    nixosConfigurations.my-pi = nixpkgs.lib.nixosSystem {
      system = "aarch64-linux";
      modules = [
        roku-audio.nixosModules.default
        {
          services.roku-audio = {
            enable = true;
            rokuIp = "192.168.1.50";
            syncDelayMs = 120;
            jitterMs = 60;
            targetObject = "kodi_multiroom";
            openFirewall = true; # opens UDP 6970 and 6971
          };
        }
      ];
    };
  };
}
```
