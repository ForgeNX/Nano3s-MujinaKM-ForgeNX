# Changelog

## v5.2.0-Nano3s-MujinaKM.15-rc1 (Unreleased, Avalon Nano 3S)
- **ipc6.log size cap, fixed**: the .14 rename-and-dup2 rotation in
  rtos_core fails on the device with EBUSY ("rotate failed at 2097158
  bytes, errno=16"), so the log kept growing past 2 MiB and ate into the
  7.5 MiB /mntapp partition. rtos_core reaches /sharefs through the Linux
  sharefs daemon, which has no truncate call, and cannot rename over a
  file it holds open. minerd now caps the log from the Linux side: once
  /sharefs/ipc6.log reaches 1 MiB it keeps the last 64 KiB (whole lines),
  truncates the same file in place and appends one "rotated" line. The
  file is never renamed or replaced, so the daemon's open descriptor stays
  valid; the daemon opens it with O_APPEND, so its next write lands at the
  new end of file. rtos_core is unchanged. The host reproduction is in
  tools/ipc6-log-rotate-repro.

## v5.2.0-Nano3s-MujinaKM.14 (Unreleased, Avalon Nano 3S)
- **Renamed**: the build is now called Nano3s-MujinaKM. This is the same code
  as v5.2.0-ixcanaan.14 under the new name; earlier builds keep their
  ixcanaan names and releases.
- **ipc6.log size cap**: rtos_core no longer relies on ftruncate, which
  reports success on /sharefs without shrinking the log. When the log
  passes 2 MiB it now opens a fresh file, renames it over
  /sharefs/ipc6.log and points the log stream at it with dup2().
- **PSU declared rating up to 240 W**: Aftermarket USB-C and Direct DC
  accept 40-240 W. Cap floor(0.93 x W) and trip floor(0.98 x W) are
  clamped to the 160 W hard ceiling and, on USB-C, to the PD contract
  read from the bus voltage minus 3 W (137 W on the 28 V / 140 W
  contract). The PSU status gains `limit_note`, shown in the dashboard
  and tuning page when the declared rating is above the effective limits.
- **Custom display image**: PUT/DELETE `/api/v0/display/image` store an
  MJIMG001 container (240x240 RGB565, at most 120 KiB) in
  /data/userconfig/display/. The dashboard converts a PNG or JPEG in the
  browser and previews it. A `custom` page joins the button cycle when an
  image is stored, with an optional hashrate overlay (text, ring or
  strip). Uploads are refused if they would eat into the OTA headroom.
- **Whole-chain stall recovery**: on .12 the chain stopped mining for
  15 h. rtos_core's STATUS slowed from one per 15 s to about one per
  90 s, then 11 of 12 chips lost telemetry and power fell to about 59 W.
  The stale-status reboot never fired, because a STATUS still landed
  inside its 300 s window, and the dead-chip watch only judges single
  chips. A new chain-stall watch now looks at the chain as a whole after
  a 180 s warmup. It trips on any of: no nonce for a known job for
  10 min (longer when the difficulty makes shares rare, up to 4 h); 7 or
  more chips missing or without telemetry, or the chain at 0 GH/s, for
  2 min; fewer than 7 STATUS messages in 5 min. It escalates one rung
  per failed step: chain re-init (at most 2 in 30 min), then a minerd
  restart (at most once an hour), then a reboot through the existing
  recovery-reboot path (at most once an hour; while that limit holds,
  the flag stays up and it asks again every 10 min).
- **Pool outages are not stalls**: nonces count, not accepted shares.
  The no-nonce check is off while no new job has arrived for 5 min, and
  nothing is judged while the chain is idle, paused or has no job.
- **API and dashboard**: `GET /api/v0/boards/{name}/chain-stall` and
  `/nano3s-detail` (`chain_stall`) report the `stalled` flag, the state
  (`ok`, `warmup`, `suspect`, `recovering`, `stalled`), the signals that
  are true now and the ones that started the last step, and the re-init,
  restart, reboot and recovery counters. The dashboard alert banner and
  the Info page show it. `POST .../chip-health/reset` also clears this
  flag.
- **Dead-chip watch**: 7 or more dead chips at once are left to the
  chain-stall watch, so the two do not re-init the same chain.
- **Power target**: the power-target loop holds the rail and clock while
  a stall is suspected. On .12 it read the idle chain's low draw as
  headroom and stepped the rail from 3964 to 3990 mV.

## v5.2.0-ixcanaan.13 (Unreleased, Avalon Nano 3S)
- **Pool latency**: every pool, V1 and SV2, now reports connect time
  (TCP), handshake time (V1 subscribe, SV2 Noise handshake) and share
  submit latency (submit to accept or reject) as last, average and p95
  over the last 64 shares, plus a count of shares with no reply after
  30 s. `GET /api/v0/pools` and the dashboard JSON carry it as
  `latency_ms {connect, handshake, share_last, share_avg, share_p95,
  share_samples, share_no_reply}`. Each pool card and the Pools page show
  it: green under 100 ms, amber 100-300 ms, red above 300 ms or no
  reply. No extra pings are sent; neither protocol needs one.
- **Dead-chip recovery**: a chip with no telemetry (below 0 C or 0 mV),
  0 GH/s at 100 % fail while the others hash, or missing from the chain
  for 4 status ticks after a 180 s warmup gets a chain re-init (the
  chip 10 drop on .11 only came back after a reboot). At most 3 re-inits
  in 30 min; after 2 failed re-inits in a row minerd restarts itself
  (at most once an hour); if the chip is still dead the watch stops and
  says a reboot is needed. `GET /api/v0/boards/{name}/chip-health` and
  `/nano3s-detail` report the state and the re-init, restart and
  recovery counters; `POST .../chip-health/reset` re-arms it. The
  dashboard banner and the Info page show it and mark dead chips.
- **High floor everywhere**: any chip at 384 MHz or more needs a rail of
  at least 3964 mV in manual tuning (`400 {"error":"high_floor"}`), in
  per-chip targets and offsets, in the tuner's V/F window and seeds, and
  in the per-chip tuner. A High row seed starts its walk at 3964 mV.
- **Hashrate autotune retired**: `PATCH /autotune-hashrate` ran on IX
  Tech's 210/338/420 MHz at 3392/3496/3704 mV anchors, not Canaan's rows.
  It now returns `410 {"error":"retired"}` (off is still accepted), a
  saved target is ignored, and its card is gone from /tuning.
- **Auto tuner is experimental**: it moved below Live Tuning into a
  collapsed Advanced Tuning section tagged Experimental, needs an "I
  understand" tick to turn on, and stays off by default.
- **Pools (from IX multipool follow-ups)**: a `stratum+ssl://` or other TLS
  pool URL is refused with a clear error instead of being dialled in
  plaintext (TLS is not supported yet), saved TLS entries are skipped,
  pool sessions are named from a counter, failover starts as soon as the
  active pool drops, and only a pool with a job gets a slot.
- **Display**: the Karpuz page is dropped for now (it stays on the
  nano3s-karpuz-anim-v2 branch). `karpuz` and `ixlogo` fall back to the
  mujina logo; the IX Tech logo stays gone.
- **PSU override chip-fault revert fixed**: .12 counted ~200 ms worker loops,
  so a chip fault reverted the override after about 0.6 s. It is now judged
  once per fresh status and needs 45 s of wall time over at least 3 fault
  readings; one bad reading trips nothing, one missing reading resets nothing.
  Chips the dead-chip recovery is re-initialising are ignored until its result
  is known. Power and thermal trips still revert at once.
- **No emojis** in the dashboard: warning signs, check marks, close
  crosses and the LED page's emoji labels are plain text now.

## v5.2.0-ixcanaan.12 (Unreleased, Avalon Nano 3S)
- **Power input** replaces the USB-C PD Input card, at the top of /tuning
  and as a compact card in the dashboard. It starts with a PSU type:
  Factory USB-C (140 W): cap 130 W, trip 137 W (or the PD contract if
  lower). Aftermarket USB-C (declared 40-140 W) and Direct DC (non-USB-C,
  declared 40-160 W): cap 0.93x, trip 0.98x. Direct DC is supported and
  shows the INA226 V/A/W; the USB-C types show the PD contract V/A.
- **PSU override** (use at your own risk): a switch under Power input,
  behind a dialog where you type I ACCEPT. The acknowledgment is stored
  in psu.conf. It unlocks a rail up to 4198 mV (26 mV grid, 3600 still
  forbidden), a base clock up to 520 MHz (516 on the UI grid) and a user
  watt cap (20-137 W on USB-C, 20-160 W on Direct DC). Without it, the
  API returns `403 {"error":"ack_required"}` above 3990 mV, 432 MHz or
  the profile trip.
- Always enforced: the 97 C thermal backstop (now in manual and preset
  modes too), a 160 W hard ceiling (INA226 6 A full scale), and the
  137 W trip on USB-C even with the override on. A power trip, a
  thermal event or a chip fault (3 ticks) turns the override off,
  drops to 432 MHz / 3990 mV and clears the acknowledgment.
- Global and per-chip sliders are coloured by zone: green is safe, amber is
  at your own risk (override on), and red needs the override. A per-chip
  clock above 432 MHz without the override returns `403 ack_required`;
  with it on, per-chip targets may go to 516 MHz.
- **Display**: the IX Tech logo page is replaced by the Karpuz pickaxe
  animation. The page name is `karpuz`; `ixlogo` still works.
- **Firmware page**: the Ix Tech maintenance notice, the ixtech.xyz
  shop links (with their Shopify UTM tracking) and the logo are gone.
  An About card has plain links to IxTechCrypto/mujina and
  256foundation/mujina plus the GPL notice. The README gets a Credits
  section.
- `PATCH /psu {"override_max_w": W}` from .11 and earlier still works.
  It now means Aftermarket USB-C at W (40-140 W).

## v5.2.0-ixcanaan.11 (Unreleased, Avalon Nano 3S)
- **Fix: Stratum V2 shares were all rejected (`difficulty-too-low`)**. The SV2
  source submitted the chip's nonce without the byte swap the V1 source
  applies, so the pool rebuilt a different header than the chip hashed.
  Regression test runs Nano-built shares through the SV2 wire encoding and the
  pool-side `ExtendedChannel::validate_share` for 4/8/16-byte extranonce slots.
- **SV2 pool difficulty**: `SetTarget` and the initial channel target are
  forwarded as `PoolDifficulty` so the scheduler drops shares below the
  pool's current difficulty, as it already does for V1.
- Unchanged: Advanced Tuning button, boxed pool layout, High 384+ rail
  floor, 137 W clock shed, rtos 521d1718 not packed.

## v5.2.0-ixcanaan.10 (Unreleased, Avalon Nano 3S)
- **Tuning modal**: the "Tuning Dashboard" text link at the bottom of
  the pop-up is now an "Advanced Tuning" button in the same `.btn`
  style as the other modal buttons, and still opens /tuning (Factory,
  Global, and per-chip). The plain link is gone so there is only one
  control.
- Unchanged: Stratum V2 pools, boxed pool layout, High 384+ rail
  floor, 137 W clock shed, rtos 521d1718 not packed.

## v5.2.0-ixcanaan.9 (Unreleased, Avalon Nano 3S)
- **Stratum V2 (encrypted pools)**: a pool URL of the form
  `stratum2+tcp://host:port/<authority_key>` connects over a Noise_NX
  encrypted, pool-authenticated extended channel (port of upstream
  256foundation/mujina #65 on stratum-apps 0.8, network+core only).
  V1 pools are unchanged; the protocol is chosen per pool from the URL.
- PUT /api/v0/pools rejects a mistyped authority key (Base58Check) with a
  400; pools.conf stores SV2 URLs as-is.
- The miner waits for an NTP-set clock before the SV2 handshake (no RTC).
- Dashboard pool boxes and the Pools page show an "SV2 · encrypted" or
  "SV1" badge per pool.
- Shared job-source types use upstream #125's protocol-neutral extranonce
  names; Nano 3S V1 extranonce bytes are unchanged.
- Pool user is no longer logged on accepted shares.
- Cargo.lock is now tracked so release dependencies are pinned.
- Unchanged: boxed pool layout (.8), Tuning Dashboard link, High 384+
  rail floor, 137 W clock shed, rtos 521d1718 not packed.

## v5.2.0-ixcanaan.8 (Unreleased, Avalon Nano 3S)
- **Dashboard pools**: each configured pool in the overview card
  renders inside its own boxed card (same border, cut-corner clip,
  padding, and panel gradient as the other dashboard cards, with the
  lime accent bar). The 1/2/3/4-column layout from .7 is unchanged.
- Unchanged: Tuning Dashboard modal link, High 384+ rail floor, 137 W
  clock shed, rtos 521d1718 not packed, 130 W factory ceiling,
  multipool PR #3 only.

## v5.2.0-ixcanaan.7 (Unreleased, Avalon Nano 3S)
- **Dashboard pools**: the overview card lists configured pools
  side-by-side in equal columns — 1/2/3 columns for 1/2/3 pools, and 4
  columns for 4 or more. The Pools card spans the full row so the
  columns have room. At 720px, 3- and 4-pool layouts wrap to two
  columns; below 480px every layout stacks to one column. Users and
  passwords are still not in the dashboard JSON or UI.
- **Tuning modal**: the hint at the bottom of the dashboard Tuning
  pop-up is now "Tuning Dashboard" and links to `/tuning` (Factory,
  Global, and per-chip), not "Per-chip station".
- Unchanged: High 384+ rail floor, 137 W clock shed, rtos 521d1718
  not packed, 130 W factory ceiling, multipool PR #3 only.

## v5.2.0-ixcanaan.6 (Unreleased, Avalon Nano 3S)
- **High 384+ rail floor**: clocks at 384 MHz and above (High 396 and the
  first two 6 MHz sheds to 390 and 384) keep a 3964 mV minimum. FIT and
  both 137 W-style trips will not write 3938 under those clocks; they
  shed domain 0 by 6 MHz instead, and never below Mid 302. Mid 302–352
  stay on FIT_MIN_MV so Mid can still settle near 3834. Clock is restored
  only after the rail has reached the next clock's floor. FIT also waits
  six samples after a move so a lagging average cannot overshoot, and the
  rail stepper records the last confirmed apply (or assumes it after 10 s).
- **Custom no-target 137 W trip**: honors the clock floor the same way.
  A Custom/manual setpoint with a blank power-target field now turns the
  previous FIT loop off instead of leaving the old Mid 95 W target running.
- **Dashboard pools**: the overview card lists every configured pool from
  the dashboard payload (name/url/difficulty/connected/weight/accepted/
  rejected/hashrate). Users and passwords are not included. The legacy
  single-pool fields remain for older clients.
- **Tuning page**: `/tuning` (and `#station`) now leads with Factory
  Low / Mid / High (same `PATCH /tuning` as the dashboard modal), then the
  Global mV and MHz sliders + inputs, then the per-chip frequency cards.
  Cards are no longer expandable: Expected, Effective (TH/s and %), and
  Fail rate sit on the card, temp stays in the hero, and the 5-minute
  hashrate / fail-rate graphs are seeded from a backend 300 s history
  (`hash_spark` / `fail_spark` on GET `/chip-targets`). The 60 s HW
  integral is unchanged.
- Unchanged: rtos 521d1718 is not packed, 130 W factory ceiling, multipool
  PR #3 only (held follow-ups stay out).

## v5.2.0-ixcanaan.4 (Unreleased, Avalon Nano 3S)
- **Per-chip manual tuning station**: a live dashboard at `/tuning#station`
  (linked from the existing global LOW/MID/HIGH/Custom card). One Nano 3S
  board panel (12 chips, 4 PLL domains, series stages 1–12) with pills for
  chip temp (not a TMP75), average chip temp, Effective and Theo TH/s,
  board voltage (V and mV), power, J/TH, HW errors + rate, and nonces.
  Each chip has Expected/Effective/Temp/1m HW/HW Errors/Valid Nonces tiles
  and Target Freq −25/−5/input/+5/+25. Apply is live; Save writes
  `tuning.conf`; Revert restores. Offsets go out through the existing
  Canaan PLL path and are clamped to 174–520 MHz and −150..+50 MHz from
  the board base. Picking a Canaan row still zeroes per-chip offsets
  (hardware, `tuning.conf`, and the station).
- **Per-chip API** (same controls a future auto-tuner will drive; the
  tuner itself is not in this release): `GET`/`PATCH /api/v0/boards/{name}/chip-targets`
  and `POST .../chip-targets/save` and `.../revert`. The GET payload
  includes per-chip Expected/Effective/temp/HW/nonces and board
  power / J/TH / temps, so a tuner can prioritize low error rate, temp,
  and expected vs effective.
- **High-row hunt fix**: FIT_POUT re-arms at 7.5 % under the goal (120.25 W
  at the 130 W cap) instead of 4.5 % (124.15 W), and the decision uses the
  mean of the last 6 INA226 readings. A single ~123.9 W dip no longer
  climbs from 3938 mV. If the latest reading is already over the cap, that
  reading is used so the rail still steps down immediately and never sits
  above 130 W.
- **`/nano3s-detail` ghsspd / spd_dh**: if the chain totals arrive as 0
  but the per-chip SmartSpeed fields are populated, the totals are filled
  from the chips. The RTOS image is unchanged (521d1718); this is only a
  dashboard-side fallback.
- Unchanged from ixcanaan.3: multipool (PR #3 only), official A3197S PLL
  order, Canaan Low/Mid/High rows, the 130 W factory ceiling, and global
  manual freq/voltage/power-target on the dashboard.

## v5.2.0-ixcanaan.3 (Unreleased, Avalon Nano 3S)
- **Multi-pool**: IxTech PR #3 (`80b4a22`) on top of ixcanaan.2. Up to four
  stratum pools, weighted 60 s slots on the single Nano 3S chain, failover
  in list order, and `GET`/`PUT /api/v0/pools` applied live in-process.
  `GET`/`PATCH /api/v0/pool` remain pool 1. Passwords are not returned.
  An existing `pool.conf` migrates to pool 1 at 100%. The dashboard Pool
  card links to the all-pools page.
- Unchanged from ixcanaan.2: official A3197S PLL order, Canaan Low/Mid/High
  rows, the 130 W factory ceiling, and the sound removal.

## v5.2.0-ixcanaan.2 (Unreleased, Avalon Nano 3S)
- **130 W on the factory supply**: on the 140 W EPR contract (and with no PD
  reading) the continuous ceiling is now 130 W instead of IxTech's 80 %
  (112 W). MaxHash, the hashrate target, the High preset (Canaan's row is
  133 W) and FIT_POUT all stop at 130 W. Smaller PD contracts keep 80 %. An
  aftermarket/custom PSU ceiling still replaces the cap, and the Aggressive
  130 W option is gone because the factory setting now gives the same 130 W.
- **No hunting at the cap**: once FIT_POUT steps down, it only steps up again
  when power is 4.5 % under the goal (one 26 mV step is ~2.9 %). At the cap
  power is never allowed above 130 W. The tuner's instantaneous trip sits 3 %
  over the ceiling (133.9 W) on the factory supply too, as it already did for
  overrides.
- Unchanged safety: 137 W PSU trip and freq-ceiling, 3990 mV rail max,
  90 C High / 97 C backstop.

## v5.2.0-ixcanaan.1 (Unreleased, Avalon Nano 3S)
IxTech's v5.2.0 with Canaan's official A3197S data and a fixed autotuner.
- **Official PLL order and tables**: A3197S PLL bring-up sequence, CPM
  table, PVT and DC-DC encoding from Canaan's canaan_sdk_for_linux
  v1.1.2-alpha (rtos_core.elf 521d1718).
- **Canaan Low/Mid/High rows**: 174/302/396 MHz, 3200/3300/3450 mV seed,
  62/95/133 W, 80/85/90 C, PLL domains base/+20/+40/+60. The rail walks
  toward the row's power target (FIT_POUT: 26 mV per 5 s). Every rail
  change goes out one 26 mV code at a time and is never coalesced into one
  jump. Rails are raised before clocks.
- **Autotuner**: IxTech's AutoTune/ChipTuner, now seeded from the Canaan
  rows. The search stays within a few 26 mV steps of the Canaan V/F line
  plus a learned per-unit offset, with a 6 MHz frequency step (Canaan's
  aging step). It judges on a longer, less noisy hashrate window and has
  per-profile temp/power caps from the rows.
- **Fixes**: control-file directives are queued instead of overwriting
  each other; the startup script's hidden 62 W power target is gone; fan
  mode and display page are restored at boot; selecting a Canaan row clears
  per-chip offsets on the chips; the log watchdog rotates in place instead
  of killing minerd (a restart could hang in the rtos IPC open).
- **Removed**: buzzer sound engine, `/api/v0/sound*`, the Sounds menu and
  the button beep.

## v5.2.0 (Unreleased)
- **Multi-pool time-slicing (`pool_config`, `pool_alloc`, `pool_director`, `scheduler`)**: up to four stratum pools, weighted 60 s slots on the single Nano 3S chain, failover in list order, and `GET`/`PUT /api/v0/pools` applied in-process. `GET`/`PATCH /api/v0/pool` remain pool 1. Passwords are not returned. An existing `pool.conf` migrates to pool 1 at 100%.
- **NerdQX Standalone Embedded Firmware (`mujina-esp32`)**:
  - Embedded firmware crate for NerdQX (ESP32-S3R8 + 4x BM1370, `192.168.4.40`).
  - Implemented 16 MB partition table with 8 MB Octal PSRAM configuration and USB-Serial-JTAG console.
  - Implemented SoftAP Wi-Fi onboarding with captive portal DNS/HTTP, serving embedded gzipped dashboard.
  - BM1370 core initialization and Stratum hashing with 1s ntime rolling, 120s sliding-window hashrate tracking, and live TPS53647 / TMP451 thermal regulation (58–61 °C sweet spot).
  - 6-screen 320x170 LCD HUD with 20 FPS display loop, live mempool.space BTC height/price over TLS, SNTP clock, and screenshot API (`PATCH /api/v0/display/screen`, `GET /api/v0/display/screenshot`).
  - Integrated 4-tier PSU presets (1A/2A/1B/4A) with fuse interlocks up to 240 W.
- **Hardware Buzzer & Sound Themes Engine (`peripheral::buzzer`, `api/v0.rs`, `dashboard.html`)**:
  - Implemented non-blocking background sound engine driving Kendryte K230 PWM piezo beeper over `/dev/input/event1` (`EV_SND`/`SND_TONE`) on Canaan Avalon Nano 3S.
  - 11 built-in melodies across 3 categories:
    - *Mining Celebrations:* `high_diff` (ascending 8-bit jackpot arpeggio C5->G6), `block_found` (Bitcoin block victory fanfare).
    - *Theme/Holiday Chimes & Anthems:* `jingle_bells` (Christmas LED), `star_spangled` (Independence Day), `marines_hymn` (United States Marine Corps anthem "From the Halls of Montezuma", authentic military march tempo 135 BPM in Eb Major), `halloween` (Bach Toccata & Fugue opening + chromatic descent), `knight_rider` (KITT synth arpeggio).
    - *Retro Video Games & Sci-Fi:* `mario` (Super Mario Bros Overworld theme), `sonic` (SEGA chant + Title Screen fanfare), `street_fighter` (Theme of World Warriors / Main Title Theme), `star_trek` (Alexander Courage Fanfare & Jerry Goldsmith TNG March Theme).
  - REST API Endpoints: `GET /api/v0/sound` (status & tune list), `POST /api/v0/sound/play` (`{"tune": "..."}` or custom `notes`), `POST /api/v0/sound/stop`, `POST /api/v0/sound/mute`.
  - Interactive "Sounds" menu modal sheet in `dashboard.html` with real-time "Now Playing" status and playback controls.
- **UBIFS Flash Protection & tmpfs Migration (`fb_page`, `fb_button`, `fb_draw`, `nano3s_ui`, `ble_setup`, `nano3s.rs`, `deploy/mujina_display_startup.sh`)**:
  - Moved ephemeral display page selection file from flash (`/mntapp/release/linux/app/fb_page`) to RAM tmpfs (`/tmp/fb_page`), permanently eliminating UBIFS `ENOSPC` errors and flash wear on the 8 MB root volume.
  - Startup script unlinks legacy `/mntapp/.../fb_page` to reclaim space/inodes and seeds `/tmp/fb_page` with `"mujina-logo"`.
  - Added explicit write-failure logging in `fb_button` instead of silently dropping errors.
  - *Behavioral Note:* Since `/tmp` resides in RAM tmpfs, the active page does not persist across cold reboots and safely resets to the boot splash screen (`mujina-logo`).
- **Circular IxTech Animated Logo Screen (`nano3s_ui`, `fb_button`, `nano3s.rs`)**:
  - Added new circular animation screen `ixlogo` placed directly before `plasma` in the button cycle (`ip -> [parasite-logo] -> ixlogo -> plasma -> mujina-logo`).
  - 150-frame, 15 FPS 10.0-second seamless loop scaled ($S=0.255$) and centered at $(120, 120)$ so that 100% of the IxTech crest and lettering stays strictly inside $R \le 108.2\text{ px}$, maintaining a $\ge 6.5\text{ px}$ buffer from the physical circular bezel ($R = 114\text{ px}$) with 0 clipped pixels.
  - Features a subtle electric violet-cyan corona rim at $R=117\text{ px}$ and 0 lit pixels outside $R=118\text{ px}$.
  - Stored as a 743.7 KB DEFLATE compressed payload (`ixlogo_anim.h`) decompressed with tiny ANSI C `tinflate` into static buffer at boot, running at <1% CPU.
- **Button Responsiveness & Zero Transition Lag (`fb_button.rs`, `driver.c`)**:
  - Changed `fb_button` page switching to fire immediately on **key-down** (`value == 1`) with 150ms debounce and synchronous 25ms buzzer confirmation click, eliminating finger-dwell delay.
  - Pre-decompresses `ixlogo` frames during boot splash (`init_ixlogo()`) to eliminate the 400ms decompression hitch on first page entry.
  - Tightened `PAGE_FILE` polling loop in `nano3s_ui` from 100ms to 25ms (40 Hz) and cached theme parsing to once per second.

## v5.1.0 (2026-11-17)
- **Core 1 Freeze Recovery, Silence Escalation & Stall Resilience (`nano3s.rs`, `nano3s_tuner_core.rs`, `nano3s_ipc_shim`)**:
  - Implemented Core 1 status age and absence monitoring (`nano3s_ipc_has_received_status`, `nano3s_ipc_status_age_ms`). When Core 1 stops sending telemetry (>60s) or has never sent status (>180s), Core 0 immediately forces fan to 100% and skips AutoTune iterations.
  - After 5 minutes of total Core 1 silence or stale status, escalates to `request_recovery_reboot("core1_stale_status")` with a 1-hour minimum suppression backoff to protect flash storage (`/data/userdata/nano/last_recovery_reboot`).
  - Added deadlock resolution for stuck paused chains: tracks consecutive paused ticks, retries `resume_from_idle()` at tick 8 (~2 min), and escalates to recovery reboot at tick 20 (~5 min).
  - Escalated `StallStage::GaveUp` in `nano3s_tuner_core.rs` (`TuneAction::RebootRecovery`) to trigger recovery reboot after 40 consecutive stalled ticks following 2 failed chain re-inits.
  - Added reboot suppression log throttling (at most once per 60s) and call-site throttling to prevent console flooding.
  - Added fan state restoration: on recovery from a stale episode, invalidates AutoTune fan cache (`invalidate_fan_cache()`) so the next tick immediately applies calculated thermal duty or restores manual duty.
- **Auto-Tuner & Power Envelope (`mujina-miner/src/board/`)**:
  - Restored persistent target mode (`power:<W>` / `hashrate:<TH/s>`) across power cycles and added warm boot recovery from the last converged `SearchMemory` setpoint (`target_memory` in `/data/userconfig/tuning.conf`) via atomic `fsync` + rename writes.
  - Scaled the instantaneous PSU safety trip per mode (`min(caps.power_w * 1.03, power_safety_w)`) and added window-mean over-cap backoff so warmup spikes do not prematurely throttle clocks while preserving per-profile limits on `Balanced`/`Quiet`.
  - Automatically resets all 12 per-chip frequency offsets (`[0; 12]`) and defaults `per_chip` tuning (`chip_tune`) to `OFF` whenever switching profiles or targets, with per-tick IPC retry until hardware acknowledges zeroed offsets.
  - Added a one-time `'warmup stall unresolved after 2 re-inits'` event when the chain stays stalled after two `ReinitChain` attempts.
  - Allowed stalled chain telemetry (`0 GH/s`, valid power, `temp_max = 0.0°C` during UART brown-outs) to emit `0.0 TH/s` metrics so `AutoTuner` advances `AVG x/20`, reverts to best, and triggers `ReinitChain` instead of freezing at `AVG 0/20`.
  - Cleared persisted `chip_offset_mhz` and `chip_tune` when disabling AutoTune (`auto_tune:off`) or switching to manual tuning (`tune:` / power-target / temp-target / autotune-hashrate).
  - Embedded and auto-provisioned `rtos_core.elf` (`sha256: 2e88ff5f2b58acbe3761a1ab083ad3c46b89b296f7491f05ca1e0970717299d1`, built from `86a64eb`) and `deploy/mujina_display_startup.sh` in `companion_binaries::sync_companion_binaries()` with `sync_all()` and a one-time reboot (`/sharefs/reboot_request` + `/sbin/reboot -f`) when `rtos_core.elf` is updated on disk during OTA bundle upgrades.
  - Added proactive rising-temperature fan pre-ramping (`dt > 0.25°C/tick` within `6°C` of target), softened cool-down damping near target (`-3%/tick` max and `28%` equilibrium floor within `4.5°C` below target), and wired `SetFanMinPercent` + proportional boost across `cap .. cap + 3°C` so mild thermal overshoots ramp smoothly instead of slamming to `100%` (reserving `100%` for `>= cap + 3°C` or missing sensors).
- **Manual Fan Arbitration & Thermal Breach Safety (`nano3s.rs`, `nano3s_auto_tune.rs`)**:
  - `PATCH /api/v0/boards/{name}/fan` with `mode: "manual"` pauses the AutoTune chip-temp fan PI loop below the thermal cap so it no longer clobbers manual fan settings on `/tmp/harness_control`.
  - Closed the loop-top race between concurrent API fan writes and `fan_tick()` by syncing `MANUAL_FAN_DUTY` at loop top and before `fan_tick()` and re-asserting `fan:manual,<duty>` on changes.
  - Preserved thermal breach protection in manual fan mode: `temp >= cap`, `SetFanFull`, or missing temperature readings force `100%` fan (`hold_full`), hold `100%` across the `cap - 5°C` release band, and restore the user's manual duty (`fan:manual,<duty>`, never `fan:auto,`) on cooldown.
- **Manual Tuning API & Web Dashboard UX (`api/v0.rs`, `dashboard.html`)**:
  - Raised manual tuning bounds in `PATCH /api/v0/boards/{name}/tuning` to match `NANO3S_ENVELOPE` (`3912 mV` max voltage, `580 MHz` max PLL domain) and rejected the forbidden `3600 mV` grid point.
  - Added `autocomplete="off"` and non-email `name` attributes to numeric tuning inputs in `dashboard.html`.
  - Redesigned `body.theme-parasite` CSS in `dashboard.html` to single `1px solid #d4d4d4` borders matching `Parasite.space`.
  - Removed unconditional `body.per_chip = true` from `applyOwner()` in `dashboard.html` so profile switches honor the backend `per_chip: false` default.
  - Updated empty tuner event log placeholder in `dashboard.html` (`warmupText`) to explain why the chain is not hashing (`"No status from the hash chain..."` when Core 1 `input_v` is missing on Nano 3S, `"Not hashing (0 GH/s)..."` at `0 GH/s`, or `"Warming up…"`).
- **Direction A Theme-Synced Circular LCD UI & Live Display API (`api/v0.rs`, `nano3s.rs`, `fb_button.rs`, `nano3s_ui`)**:
  - Added `GET /api/v0/display` and `PATCH /api/v0/display` (returning `400 Bad Request` vs `500 Internal Server Error`, atomically persisted with `sync_all()` to `/data/userconfig/theme.conf` and `/tmp/ui_theme`) synced live with the dashboard `#uitheme` selector (`cyberpunk`, `minimal`, `parasite`).
  - Re-themed all `240x240` circular LCD screens (`mujina-logo` splash, `nano3s` main mining stats, `nano3s-tuner` 12-chip thermal corona, `ip` network/RSSI screen, Parasite-only `parasite-logo` screen after `ip`, and shared `plasma` Bitcoin Plasma disk across all themes; removed `nano3s-diag` and `pizza`).
  - Added 25 FPS animated perimeter rings on `mujina-logo` and `parasite-logo` and single-border `Parasite.space` dial arcs/cards.
  - Optimized `ui_draw_radial_ticks` to a single-pass `O(ring_lut_len)` LUT traversal and added early radial bounds rejection in `ui_draw_smooth_arc`, cutting 25 FPS splash CPU load in half on K230.
  - Replaced the legacy LVGL `wifi-setup` screen in `nano3s_ui` with a 20 FPS theme-synced (`cyberpunk`, `minimal`, `parasite`) screen featuring an anti-aliased animated Bluetooth symbol and expanding radio wave arcs.
  - Fixed the `ble_setup` `"wifi-setup"` display page respawn loop (`ble_setup.rs`, `mujina_display_startup.sh`, and `companion_binaries` auto-sync of `/data/ble_setup`) so provisioned units wait for `wlan0` IP before starting BLE setup and restore `fb_page` to `nano3s` rather than overwriting the screen back to `"wifi-setup"`.
  - Committed standalone asset generator `nano3s_ui/tools/generate_firmware_ui_assets.py` (`numpy`, `pymupdf`, `Pillow`) and `nano3s_ui/tools/assets/parasite_logo.png`.

## v5.0.8 (2026-11-13)
- **Streaming OTA Firmware Upload (`mujina-miner/src/api/v0.rs`)**:
  - `POST /api/v0/firmware/bundle` and `POST /api/v0/firmware/{target}` now stream the upload to `<live_path>.new` instead of buffering the whole body in RAM, fixing the out-of-memory kill of `mujina-minerd` on 94 MB Nano 3S boards during ~21.5 MB OTA uploads.
  - Validates `\x7fELF` and `nano3s_ipc_` incrementally (including across chunk boundaries), rejects truncated streams and trailing bytes, `fsync`s staged files and the parent directory, and only renames once every section has staged successfully.
  - A process-wide upload lock returns `409 CONFLICT` ("firmware update already in progress") for concurrent uploads so a retry cannot swap a partial `.new` over the live binary.
  - Stale `*.new` files are unlinked before the free-space check and at daemon startup, so an interrupted upload no longer causes a false `507 INSUFFICIENT_STORAGE`.

## v5.0.7 (2026-11-12)
- **Unified Web UI Navigation & Layout (`dashboard.html`, `led.html`, `firmware.html`, `info.html`, `pool.html`, `tuning.html`)**:
  - Standardized all six web pages onto the unified 10-item `.menubar` (`Dashboard`, `Power`, `Tuning`, `Fan`, `Fan Curve`, `Pool`, `LED`, `Firmware`, `Display`, `Info`) and `1120px` `.wrap` container so menus never disappear or shrink when switching tabs.
  - Extended `openFromHash()` in `dashboard.html` to support `#power`, `#tuning`, `#fan`, `#curve`, `#pool`, and `#display` deep links from subpages.
- **Toggle Switches & Mobile UX**:
  - Replaced the raw `#ownContinuous` checkbox in `dashboard.html` and upgraded `#atEnable` in `tuning.html` with `44px`-tall `.toggle-row` pill switches and explicit `ON`/`OFF` state indicators.
  - Synchronized `mujina-theme` (`cyberpunk`, `minimal`, `parasite`) across all subpages, added `viewport-fit=cover`, gated `:hover` states behind `@media (hover: hover) and (pointer: fine)`, enlarged mobile form inputs/selects (`44px`, `16px` font) and LED slider thumbs (`24px`), and added instant `MJBUNDL1` header validation on file selection in `firmware.html`.

## v5.0.6 (2026-11-12)
- **LED Web UI (`led.html`)**:
  - Preserved the full `.menubar` / `.menubtn` navigation bar and `1120px` layout width on `/led` to match `/dashboard`, eliminating parent menu shrinking on desktop and mobile.
  - Prevented accidental effect selection during touch scrolling/finger movement on phones by gating `:hover` to `@media (hover: hover) and (pointer: fine)`, adding drag-cancelling tap handling (`wireTapButton`), and guarding `pollState()` against racing with local `pushState()` updates.
- **LED Effects (`nano3s.rs` & `led.html`)**:
  - Upgraded `ChaseRainbow` (`chase_rainbow`) to a Cylon-style directional comet sweep with a 3-pixel decaying tail (`[1.0, 0.55, 0.25, 0.08]`) bouncing smoothly end-to-end across a full `360°` rainbow spectrum (`40°` per LED with rotating phase).
  - Extracted shared `AnimState::advance_scanner` and `AnimState::comet_level` helpers and added unit test `anim_state_chase_rainbow_head_tail_and_spectrum`.
