# RFofs User Manual

RFofs is a real-time FOF (Formant-Wave-Function) granular synthesizer. It
runs as a JACK client and plays grains ("FOFs") that other programs schedule
through a small C library.

- [Overview](#overview)
- [Installation](#installation)
- [Part I — The server (`rfofs`)](#part-i--the-server-rfofs)
- [Part II — The client library (`librfofs_client`)](#part-ii--the-client-library-librfofs_client)
- [Part III — The offline library (`librfofs_offline`)](#part-iii--the-offline-library-librfofs_offline)
- [Troubleshooting](#troubleshooting)

## Overview

RFofs has two parts, and a third for rendering to a file:

- **The server, `rfofs`.** A JACK client that renders the audio. It has no
  user interface and schedules nothing by itself: every grain comes from a
  client.
- **The client library, `librfofs_client.so`,** with its header
  `rfofs_client.h`. Your program (C, Racket, or anything else with a C FFI)
  loads it to connect to a running server, schedule grains, stop them early,
  and read the server's settings and statistics.

- **The offline library, `librfofs_offline.so`,** with its header
  `rfofs_offline.h`. It renders grains to a sound file with the same engine
  as the server, and needs neither the server nor JACK. See
  [Part III](#part-iii--the-offline-library-librfofs_offline).

The server and the client library talk through a POSIX shared-memory segment named `/rfofs_ctl`. No
network or sockets are involved, so server and client must run on the same
machine.

**One client process at a time.** A single client process may submit from
any number of threads at once. Connecting two client *processes* to the same
server at the same time is not supported.

## Installation

From the repository root:

```sh
make build
sudo make install        # installs to /usr/local by default
```

This installs:

| File | Location |
| --- | --- |
| `rfofs` (server) | `/usr/local/bin/rfofs` |
| `librfofs_client.so` | `/usr/local/lib/` |
| `rfofs_client.h` | `/usr/local/include/` |
| `librfofs_offline.so` | `/usr/local/lib/` |
| `rfofs_offline.h` | `/usr/local/include/` |

Use `make install PREFIX=/opt/rfofs` for another location. To enable the
scheduling statistics (see [Statistics](#statistics)), build with
`cargo build --release --workspace --features statistics` before
`sudo make install`.

Builds are optimised for the CPU of the machine that compiles them. Don't
copy the binaries to another machine; rebuild there. See
[README.md](README.md#installation) for the details.

---

## Part I — The server (`rfofs`)

### Running the server

1. Start JACK first. `rfofs` will not start a JACK server itself.
2. Run `rfofs` with the options you need, for example:

   ```sh
   rfofs --mode ambiO3D3
   ```

3. When it prints
   `rfofs server running — connect with rfofs-client, press Enter to quit`,
   it is ready for clients.
4. Connect its output ports (`rfofs:out_0`, `rfofs:out_1`, …) with your JACK
   patchbay.
5. Press **Enter** in its terminal to quit.

The server takes its sample rate and block size from JACK. The JACK block
size must be **1024 frames or less**, or `rfofs` refuses to start.

### Command-line options

| Option | Default | Meaning |
| --- | --- | --- |
| `-m`, `--mode <MODE>` | `stereo` | Output format: `mono`, `stereo`, or an ambisonic mode such as `ambiO1D3`. See [Output modes](#output-modes). Fixed for as long as the server runs. |
| `-c`, `--clock-mode <MODE>` | `frame-time` | Which JACK clock drives scheduling at startup: `frame-time` (or `1`) or `transport` (or `2`). Clients can change it later. See [Clock modes](#clock-modes). |
| `-n`, `--n-slots <N>` | `256` | Number of slots in the scheduling wheel (maximum 256). Sets how far ahead grains can be scheduled. See [Scheduling window](#scheduling-window-and-capacities). |
| `-k`, `--slot-capacity <M>` | `64` | Maximum number of grains that can start in one block. |
| `-i`, `--ingress-capacity <N>` | `4096` | Size of the server's internal queues for incoming grains. |
| `--help`, `--version` | | Print help or version. |

**Environment variable:** `RFOFS_SHM_NAME` changes the shared-memory name
from `/rfofs_ctl`. Set the same value for the server and the client if you
use it.

### Output modes

The mode sets the number of output ports and how each grain's position
(`azm`, `elev`, `distance`) turns into per-port gains. Ports are named
`out_0` to `out_<N-1>`.

In every mode, `distance` scales the direct sound by **1/distance**:
`distance = 1` is unity gain, `2` is half, and so on. Distances below 0.01
count as 0.01, and `distance <= 0` means no attenuation.

#### `mono`

One port, `out_0`. Direction is ignored.

#### `stereo`

Two ports: `out_0` is **left** and `out_1` is **right**. Panning is
equal-power and uses azimuth only:

| `azm` (radians) | Position |
| --- | --- |
| `-π/2` (−1.5708) | hard left |
| `0` | centre |
| `+π/2` (+1.5708) | hard right |

Values outside ±π/2 are clamped. **In stereo, positive azimuth is to the
right.** This is the opposite of the ambisonic modes.

### Ambisonics (AmbiX)

#### Format at a glance

> **Ambisonic output is AmbiX: ACN channel order, SN3D normalisation, no
> Condon–Shortley phase.**
>
> - It is **not** FuMa (Furse–Malham). There is no W, X, Y, Z ordering, and W
>   has gain **1**, not 1/√2.
> - It is **not** N3D.
> - Set your decoder, visualiser, or recorder to **"ACN / SN3D"** (AmbiX).
>   This is the default in the IEM Plug-in Suite, SPARTA, and most current
>   tools.

Any order is supported. Higher orders are real spherical-harmonic
encodings, not copies of first order.

#### Choosing a mode

```text
ambiO<n>D<d>[R<k>]
```

| Part | Meaning |
| --- | --- |
| `O<n>` | Ambisonic order `n` (1, 2, 3, …). |
| `D3` | Full sphere (periphonic): uses azimuth and elevation. |
| `D2` | Horizontal only. See [2D modes](#2d-modes-d2). |
| `R0` | *(optional)* Adds a 1-channel reverb send. |
| `R1` | *(optional)* Adds a first-order AmbiX reverb send. |

Examples: `ambiO1D3`, `ambiO3D3`, `ambiO2D2`, `ambiO1D3R0`, `ambiO3D3R1`.

Number of ports:

| | Direct channels | + `R0` | + `R1` |
| --- | --- | --- | --- |
| `D3`, order n | (n+1)² | +1 | +4 |
| `D2`, order n | 2n+1 | +1 | +3 |

For example, `ambiO1D3` has 4 ports, `ambiO3D3` has 16, and `ambiO3D3R1`
has 20.

#### Coordinates

| Parameter | Unit | Convention |
| --- | --- | --- |
| `azm` | radians | Measured from straight ahead, **counter-clockwise seen from above: positive is to the LEFT**, negative is to the right. `π/2` = hard left, `-π/2` = hard right, `±π` = behind. |
| `elev` | radians | `0` = horizontal plane, **positive is up**, `π/2` = straight up, `-π/2` = straight down. |
| `distance` | arbitrary units | Direct-sound gain is 1/distance; `1` is unity. Also controls the reverb send. See [Reverb send](#reverb-send-r0-r1). |

This is the standard AmbiX / ISO convention. **It is the opposite of stereo
mode for `azm`.** A client that switches between stereo and ambisonic
servers should negate `azm` when it targets stereo if it wants the same
side.

#### Port layout, 3D (`D3`)

Ports follow ACN order: channel `l² + l + m` for degree `l`, index
`m = −l … l`. Port `out_k` carries ACN channel `k`.

First order (`ambiO1D3`):

| Port | ACN | Name | Gain for a grain at (azm = a, elev = e) |
| --- | --- | --- | --- |
| `out_0` | 0 | W | 1 |
| `out_1` | 1 | Y | cos e · sin a |
| `out_2` | 2 | Z | sin e |
| `out_3` | 3 | X | cos e · cos a |

Second order (`ambiO2D3`) adds:

| Port | ACN | Name | Gain |
| --- | --- | --- | --- |
| `out_4` | 4 | V | (√3/2) · cos² e · sin 2a |
| `out_5` | 5 | T | (√3/2) · sin 2e · sin a |
| `out_6` | 6 | R | (3 sin² e − 1) / 2 |
| `out_7` | 7 | S | (√3/2) · sin 2e · cos a |
| `out_8` | 8 | U | (√3/2) · cos² e · cos 2a |

Third order adds ACN 9–15, and so on. All of these are then multiplied by
the grain's amplitude and 1/distance.

Quick checks: a grain straight ahead (a = 0, e = 0) gives W = 1, X = 1, and
Y = Z = 0. Straight left (a = π/2) gives Y = 1. Straight up (e = π/2) gives
Z = 1.

#### 2D modes (`D2`)

Horizontal-only modes output only the **sectoral** components (those with
`|m| = l`), in ascending ACN order, still with **SN3D** weights:

| Port | ACN | Name |
| --- | --- | --- |
| `out_0` | 0 | W |
| `out_1` | 1 | Y |
| `out_2` | 3 | X |
| `out_3` | 4 | V |
| `out_4` | 8 | U |
| `out_5` | 9 | (order 3, m = −3) |
| `out_6` | 15 | (order 3, m = +3) |

In general, `out_0` is W, `out_{2l−1}` is order `l` with `m = −l` (the
sine term), and `out_{2l}` is order `l` with `m = +l` (the cosine term).

Things to know about 2D output:

- The weights are **SN3D**, not the 2D "circular harmonic" (SN2D)
  normalisation that some horizontal-only decoders expect.
- Elevation is still applied: a grain above the plane gets smaller
  horizontal components. Keep `elev = 0` for a purely horizontal scene.
- To feed a 3D AmbiX decoder, route these ports to the ACN channels shown
  above (0, 1, 3, 4, 8, 9, 15, …) and leave the other inputs silent.

#### Reverb send (`R0`, `R1`)

The reverb ports come **after** all the direct ports. They are a send for
you to feed into your own reverb. `rfofs` doesn't add any reverb itself.

- `R0`: one port with the grain signal at gain 1, i.e. an omnidirectional
  (W-only) send.
- `R1`: a first-order AmbiX send (W, Y, Z, X in 3D; W, Y, X in 2D), always
  first order whatever the main order is.
- The send is **not** attenuated by distance, so the direct/reverb ratio
  falls as a grain moves away.
- The send is **muted** for grains with `distance < 1`. Near sounds stay
  dry.

Example: `ambiO2D3R1` has 13 ports:

| Ports | Content |
| --- | --- |
| `out_0` … `out_8` | Direct sound, ACN 0–8 (W Y Z X V T R S U) |
| `out_9` … `out_12` | Reverb send, first order: W, Y, Z, X |

### Clock modes

Every grain has a `start_sample`: an absolute sample number on the server's
clock. The clock mode chooses which JACK clock that is:

| Mode | Value | Clock | Use when |
| --- | --- | --- | --- |
| `frame-time` | `1` | JACK's frame counter. It always runs, starting from when JACK started. | Free-running performance (the default). |
| `transport` | `2` | The JACK transport position. It stops, starts, and jumps when the transport does. | Following a DAW's or sequencer's transport. |

Clients can read and change the mode while the server runs (see
[Clock mode](#clock-mode)). A change takes effect from the next audio block.

**Caution:** switching to a clock that reads *lower* than the current one
(for example from `frame-time` to a stopped or rewound transport) can hold
back new grains until the new clock catches up with where scheduling had
already reached. Switching to a higher-reading clock is always safe.

### Scheduling window and capacities

Grains are scheduled ahead of time and start sample-accurately, even in the
middle of a block.

- **Window.** The server can hold grains up to `n_slots × block size`
  samples ahead. With the defaults (256 slots) and a 256-frame JACK buffer
  at 48 kHz, that is 65 536 samples, about 1.4 s.
- **Further ahead.** Grains beyond the window wait in a queue and enter the
  window when their time comes. That queue holds up to `--ingress-capacity`
  grains (default 4096). Grains arriving while it is full are dropped.
- **Too late.** A grain whose `start_sample` has already passed when the
  server gets to it is **dropped**, not played late. Always add headroom
  (see [Timing](#timing-scheduling-a-grain)).
- **Too many at once.** At most `--slot-capacity` grains (default 64) can
  start in the same block. Any extra grains are dropped.

If grains go missing, build with the `statistics` feature and read the
[statistics](#statistics). The counters `too_late`, `too_early`, and
`slot_full` tell you which of these limits you hit.

---

## Part II — The client library (`librfofs_client`)

### Linking

- **C/C++:** `#include <rfofs_client.h>` and link with `-lrfofs_client`.
  For example:
  `cc app.c -I/usr/local/include -L/usr/local/lib -lrfofs_client`.
  If the library isn't found at run time, add `/usr/local/lib` to
  `LD_LIBRARY_PATH` or run `sudo ldconfig`.
- **Racket:** `(ffi-lib "librfofs_client")`. See the
  [Racket example](#racket-example).
- **Rust:** depend on the `rfofs-client` crate in this workspace.

### Connecting

```c
ClientHandle *h = rfofs_connect();
if (!h) { /* no rfofs server running, or a version mismatch */ }
/* ... */
rfofs_disconnect(h);
```

- `rfofs_connect` returns `NULL` if no server is running or if the server
  was built from an incompatible version. Start the server first.
- Every function accepts a `NULL` handle safely and returns its error or
  zero value.
- All functions are safe to call from any thread.
- Don't use a handle after `rfofs_disconnect`.

Server information, available after connecting:

| Function | Returns |
| --- | --- |
| `rfofs_sample_rate(h)` | JACK sample rate in Hz (`float`) |
| `rfofs_block_size(h)` | JACK buffer size in frames |
| `rfofs_clock_mode(h)` | Current clock mode (`RFOFS_CLOCK_JACK_FRAME_TIME` = 1 or `RFOFS_CLOCK_JACK_TRANSPORT` = 2) |
| `rfofs_stats_enabled(h)` | Whether the server keeps statistics |

The client cannot query the output mode (mono, stereo, or ambisonic). Your
program has to know how the server was started.

### Timing: scheduling a grain

`start_sample` is an **absolute** sample number on the server's clock. It is
**not** relative to "now" or to when you connected. To schedule a grain:

1. Read the server's current position with `rfofs_next_block_sample(h)`.
   This is the first sample of the next audio block.
2. Add **headroom**, at least a couple of blocks plus a few milliseconds.
   The server picks up new requests about every half millisecond, and a
   grain that arrives after its start time is dropped.
3. Add the musical offset you want.

```c
uint64_t now      = rfofs_next_block_sample(h);
float    sr       = rfofs_sample_rate(h);
uint64_t headroom = 4 * rfofs_block_size(h);          /* e.g. 4 blocks */
uint64_t start    = now + headroom + (uint64_t)(0.5f * sr);  /* +0.5 s */
```

`rfofs_next_block_sample` only changes once per audio block.
`rfofs_estimated_current_sample(h)` returns a smoothly increasing
*estimate* between blocks, which is useful for display or for trimming
headroom. For scheduling, the exact value plus headroom is the safer choice.

For a sequence of grains, compute start times from one reference point
(`start + i * period`) rather than re-reading the clock for each grain.
That keeps the rhythm exact.

### Grain parameters

```c
int32_t rfofs_add_fof(ClientHandle *h,
                      uint64_t id, uint64_t start_sample,
                      float f, float gliss, float phi, float amp,
                      float alpha, float beta, float fade_level, float fade_dur,
                      float azm, float elev, float distance);
```

| Parameter | Unit | Meaning |
| --- | --- | --- |
| `id` | — | `0` = fire-and-forget. Non-zero = trackable, so it can be stopped with `rfofs_kill`. See [Ids and stopping grains](#ids-and-stopping-grains). |
| `start_sample` | samples, absolute | When the attack begins. See [Timing](#timing-scheduling-a-grain). |
| `f` | Hz | Formant (carrier) frequency at the start of the grain. |
| `gliss` | octaves per second | Pitch glide during the grain. `0` = none, positive = up, negative = down. |
| `phi` | radians | Initial phase of the carrier sine. |
| `amp` | linear | **True peak** amplitude of the grain. The envelope is normalised so the peak equals `amp` whatever `alpha` and `beta` are. |
| `alpha` | s⁻¹ | Exponential decay rate: the envelope decays as e^(−alpha·t). Larger = shorter ring, wider formant bandwidth. |
| `beta` | seconds | Attack time (a half-cosine rise). Larger = softer onset, narrower skirts. |
| `fade_level` | ratio of the peak | When the decay falls to this level, a final linear fade-out starts. For example `0.001` ≈ −60 dB. |
| `fade_dur` | seconds | Length of that final fade-out. |
| `azm` | radians | Azimuth. **Stereo: positive = right. Ambisonic: positive = left** (AmbiX). See [Coordinates](#coordinates). |
| `elev` | radians | Elevation, positive up. Ambisonic modes only. |
| `distance` | — | Gain 1/distance (`1` = unity). Controls the reverb send in `R0`/`R1` modes. |

**Grain lifetime:** attack (`beta` seconds) → exponential decay → linear
fade-out (`fade_dur` seconds) once the envelope reaches `fade_level`, or
when killed → silent and freed. With `alpha <= 0` or `fade_level <= 0`, the
grain never fades out by itself and rings until killed.

`rfofs_amax(alpha, beta)` returns the raw envelope peak the engine divides
by to make `amp` the true peak. You rarely need it. It needs no connection.

### Ids and stopping grains

- `id = 0`: fire-and-forget. The grain plays its full course and cannot be
  stopped.
- `id != 0`: the grain can be stopped early with

  ```c
  rfofs_kill(h, id, fade_dur_seconds);
  ```

  which starts a linear fade-out of the given length from the grain's
  current level.
- Non-zero ids must be **unique among grains playing at the same time**.
  The server doesn't scope ids per thread, so if several of your threads
  create ids, coordinate them yourself (for example with an atomic
  counter).
- A kill only affects a grain that has **already started**. Killing an id
  that hasn't started yet, has finished, or doesn't exist does nothing.

#### Groups

An id can also carry a group in its high bits:
`id = (group << RFOFS_GROUP_SHIFT) | seq`, with `RFOFS_GROUP_SHIFT = 40`.
Group 0 means no group, so ids below 2⁴⁰ belong to none. Grains of one group
can be stopped together:

```c
rfofs_kill_group(h, group, fade_dur_seconds);
```

- Every sounding grain of the group starts a linear fade-out of `fade_dur`.
- Grains of the group that start later are dropped. That includes grains
  already queued for a later start, which a plain `rfofs_kill` cannot reach.
  The server keeps dropping them for 10 s (`KILLED_GROUP_HOLD_SECONDS`), then
  forgets the group. It remembers the last 64 killed groups.
- Do not reuse a group soon after killing it.
- One request covers the whole group, so killing many grains cannot fill
  the kill ring.
- Group 0 is ignored.

### Return values

`rfofs_add_fof`, `rfofs_kill`, `rfofs_kill_group`, `rfofs_set_clock_mode`, and
`rfofs_reset_stats` return:

| Value | Meaning | What to do |
| --- | --- | --- |
| `0` | Accepted | — |
| `-1` | `NULL` handle | Connect first. |
| `-2` | Request queue full (add/kill), or unknown clock mode (set mode) | For add/kill: you are submitting faster than the server reads. Wait briefly and retry. |

`0` means the request was *queued*, not that the grain will play. A grain
can still be dropped later if it is too late or its block is full (see
[Scheduling window](#scheduling-window-and-capacities)).

### Clock mode

```c
rfofs_set_clock_mode(h, RFOFS_CLOCK_JACK_TRANSPORT);  /* or RFOFS_CLOCK_JACK_FRAME_TIME */
uint32_t mode = rfofs_clock_mode(h);
```

The change applies from the server's next block. There is no confirmation,
so poll `rfofs_clock_mode` if you need to be sure. Read the caution under
[Clock modes](#clock-modes) before switching while grains are scheduled.

### Statistics

Available when the server was built with `--features statistics`. Check
first:

```c
if (rfofs_stats_enabled(h)) {
    RfofsStats s;
    rfofs_get_stats(h, &s, sizeof s);   /* always pass sizeof YOUR struct */
    printf("late=%llu full=%llu\n",
           (unsigned long long)s.too_late, (unsigned long long)s.slot_full);
}
rfofs_reset_stats(h);                   /* start a new measurement window */
```

Without the feature, every field reads as 0. If you mirror `RfofsStats` by
hand (for example in Racket), pass *your* struct's size as the last
argument. [rfofs-client/STATS.md](rfofs-client/STATS.md) explains every
field, how to read them together, and this ABI rule.

### Function reference

| Function | Purpose |
| --- | --- |
| `rfofs_connect()` | Attach to the running server. Returns a handle or `NULL`. |
| `rfofs_disconnect(h)` | Release the handle. |
| `rfofs_sample_rate(h)` | Server sample rate (Hz). |
| `rfofs_block_size(h)` | Server block size (frames). |
| `rfofs_next_block_sample(h)` | Exact clock position: first sample of the next block. |
| `rfofs_estimated_current_sample(h)` | Smoothly extrapolated clock estimate. |
| `rfofs_clock_mode(h)` | Current clock mode. |
| `rfofs_set_clock_mode(h, mode)` | Switch clock mode. |
| `rfofs_add_fof(h, …)` | Schedule a grain. |
| `rfofs_kill(h, id, fade_dur)` | Fade out a tracked grain early. |
| `rfofs_kill_group(h, group, fade_dur)` | Fade out every grain of a group and drop its later grains. |
| `rfofs_amax(alpha, beta)` | Envelope normalisation factor (no handle needed). |
| `rfofs_stats_enabled(h)` | Whether statistics are being kept. |
| `rfofs_get_stats(h, out, size)` | Read a statistics snapshot. |
| `rfofs_reset_stats(h)` | Zero the statistics. |

[rfofs_client.h](rfofs-client/rfofs_client.h) holds the full documentation
of each function.

### C example

Plays a short vowel-like cluster: three formants, one grain each, every
10 ms for one second. The server is assumed to be in `ambiO1D3`, with the
sound placed 45° to the left and 30° up.

```c
#include <math.h>
#include <stdio.h>
#include <rfofs_client.h>

int main(void) {
    ClientHandle *h = rfofs_connect();
    if (!h) { fprintf(stderr, "rfofs is not running\n"); return 1; }

    float    sr    = rfofs_sample_rate(h);
    uint64_t t0    = rfofs_next_block_sample(h) + 4 * rfofs_block_size(h);
    uint64_t step  = (uint64_t)(0.010f * sr);          /* 10 ms = 100 Hz */
    float formants[3] = { 650.0f, 1080.0f, 2650.0f };
    float amps[3]     = { 0.3f,   0.15f,   0.05f   };

    float azm  = (float)M_PI / 4;   /* 45° LEFT (AmbiX: positive = left) */
    float elev = (float)M_PI / 6;   /* 30° up */

    for (int i = 0; i < 100; i++) {
        for (int k = 0; k < 3; k++) {
            int32_t rc;
            while ((rc = rfofs_add_fof(h, 0, t0 + i * step,
                                       formants[k], 0.0f, 0.0f, amps[k],
                                       80.0f, 0.003f, 0.001f, 0.005f,
                                       azm, elev, 1.0f)) == -2)
                ;   /* queue momentarily full: retry */
        }
    }

    rfofs_disconnect(h);
    return 0;
}
```

Build with `cc vowel.c -lrfofs_client -lm -o vowel`.

### Racket example

```racket
#lang racket
(require ffi/unsafe ffi/unsafe/define)

(define-ffi-definer define-rfofs (ffi-lib "librfofs_client"))

(define-rfofs rfofs_connect           (_fun -> _pointer))
(define-rfofs rfofs_disconnect        (_fun _pointer -> _void))
(define-rfofs rfofs_sample_rate       (_fun _pointer -> _float))
(define-rfofs rfofs_block_size        (_fun _pointer -> _uint32))
(define-rfofs rfofs_next_block_sample (_fun _pointer -> _uint64))
(define-rfofs rfofs_add_fof
  (_fun _pointer _uint64 _uint64
        _float _float _float _float      ; f gliss phi amp
        _float _float _float _float      ; alpha beta fade_level fade_dur
        _float _float _float             ; azm elev distance
        -> _int32))
(define-rfofs rfofs_kill (_fun _pointer _uint64 _float -> _int32))
(define-rfofs rfofs_kill_group (_fun _pointer _uint32 _float -> _int32))

(define h (rfofs_connect))
(unless h (error 'rfofs "no running rfofs found"))

(define sr (rfofs_sample_rate h))
;; start_sample is ABSOLUTE: take the server's clock, add headroom,
;; then add the offset you want (here 0.1 s).
(define start (+ (rfofs_next_block_sample h)
                 (* 4 (rfofs_block_size h))
                 (exact-round (* 0.1 sr))))

;; A440 grain, fire-and-forget (id 0), centred, unity distance.
(rfofs_add_fof h 0 start 440.0 0.0 0.0 0.5 10.0 0.01 0.001 0.01 0.0 0.0 1.0)

;; A long tracked grain (id 42) that never fades by itself (alpha 0),
;; stopped with a 200 ms fade once it has started.
(rfofs_add_fof h 42 start 220.0 0.0 0.0 0.3 0.0 0.01 0.001 0.01 0.0 0.0 1.0)
(sleep 1)
(rfofs_kill h 42 0.2)

(rfofs_disconnect h)
```

To check a setup without writing any code, run the bundled smoke test from
the repository while the server is running:

```sh
cargo run --release -p rfofs-client --example shm_client_smoke
```

---

## Part III — The offline library (`librfofs_offline`)

`librfofs_offline.so` renders grains to a WAV file (32-bit float) instead of
playing them. It uses the server's engine and panning, so a file sounds as
the same grains would live, and its ambisonic output is
[AmbiX](#ambisonics-ambix) too. It is independent of the server: nothing
needs to be running, and it does not use JACK.

Link with `-lrfofs_offline` and include `rfofs_offline.h`.

### Rendering a file

```c
OfflineHandle *job = rfofs_offline_open("out.wav", 48000.0f, "ambiO1D3R1", 512);
if (!job) { /* unknown mode, or the file cannot be opened */ }

rfofs_offline_add_fof(job, start_sample, f, gliss, phi, amp, alpha, beta,
                      fade_level, fade_dur, azm, elev, distance);
/* ... more grains, in any order ... */

int64_t dropped = rfofs_offline_close(job, min_samples);
```

- **Mode.** The same notation as the server's `-m` option: `mono`, `stereo`
  or `ambiO<n>D<2|3>[R<0|1>]` (see [Output modes](#output-modes)). It fixes
  the file's channel count, which `rfofs_offline_channels` returns.
- **Grains.** The parameters are those of `rfofs_add_fof` (see
  [Grain parameters](#grain-parameters)) without the id. `start_sample`
  counts from the start of the file, not from a server clock.
- **Order.** Grains may be added in any order. They are kept in memory and
  rendered, sorted by start time, by `rfofs_offline_close`, which is
  therefore where the time is spent.
- **Length.** The file runs until the last grain has decayed. `min_samples`
  makes it at least that long (rounded up to a whole block); pass 0 for no
  minimum.

A job is not thread-safe: use it from one thread at a time.

### Function reference

| Function | Returns |
| --- | --- |
| `rfofs_offline_version()` | The library's name and version, a static string. |
| `rfofs_offline_open(path, sample_rate, mode, block_size)` | A job, or `NULL` on an unknown mode, a non-positive `sample_rate` or `block_size`, or a file that cannot be opened. |
| `rfofs_offline_channels(job)` | The file's channel count; 0 for `NULL`. |
| `rfofs_offline_add_fof(job, start_sample, …)` | 0, or -1 for `NULL`. |
| `rfofs_offline_close(job, min_samples)` | The number of grains dropped (0 when all were rendered), -1 for `NULL`, -2 if rendering failed. The job is released. |

Grains are dropped only when more of them start within one block than the
renderer's queue holds (4096).

---

## Troubleshooting

| Symptom | Likely cause and fix |
| --- | --- |
| `rfofs_connect` returns `NULL` | The server isn't running, or the server and library were built from different versions. Rebuild and reinstall both. If you use `RFOFS_SHM_NAME`, it must match on both sides. |
| `rfofs` exits at startup | JACK isn't running, the JACK buffer size is over 1024, or `--n-slots` is over 256. |
| Silence, but calls return 0 | Start times are in the past (`start_sample` must be absolute plus headroom), or the ports aren't connected. In `transport` clock mode, check that the transport is rolling and that you schedule relative to the transport position. |
| Some grains missing | Too late, too many in one block (`--slot-capacity`), or too far ahead while the waiting queue is full. Use the [statistics](#statistics). |
| Left and right swapped | Stereo treats positive `azm` as **right**. Ambisonic modes treat it as **left**. |
| Ambisonic image wrong, e.g. sources in the wrong place or too wide or narrow | The decoder is set to FuMa or N3D. Set it to **ACN / SN3D (AmbiX)**. For `D2` modes, check the port-to-ACN routing in [2D modes](#2d-modes-d2). |
| `rfofs_add_fof` returns `-2` | You are submitting faster than the server reads. Retry after a short pause, or spread submissions over time. |
| Grain won't stop with `rfofs_kill` | It was submitted with `id = 0`, hasn't started yet, or another grain with the same id replaced it. |
