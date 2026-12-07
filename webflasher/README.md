# K230 web flasher module

`assets/js/k230-flasher.js` writes a full Avalon Nano 3S image (`.kdimg`, see `docs/nano3s-kdimg.md`) from the browser over WebUSB. The karpuzmining.com `/flash/` page (theme `karpuz-2026`, `assets/js/flash.js`) imports it. This is an ES module with no build step and no third-party code. It ships three files that must stay together:
- `k230-flasher.js`
- `loader_spi_nand.bin`
- `LICENSE.k230_flash_py`, plus `loader_spi_nand.bin.PROVENANCE.md`

## Interface (as agreed with the page)

```js
isSupported(): boolean        // secure context and navigator.usb
connect(): Promise<USBDevice> // requestDevice({ filters: [{ vendorId: 0x29F1, productId: 0x0230 }] }); does not open it
flash(device, source, { sha256, size, onProgress(bytesDone, total, phase), onLog(line), signal }): Promise<void>
```

`source` is a `Blob` of the published bytes, either `.kdimg.gz` or a raw `.kdimg`. `sha256` and `size` describe those bytes. A same-origin URL also works; any other origin, or a redirect to one, is refused.

What `flash()` does, in order:

| phase | what happens |
|---|---|
| `verify` | Checks size and SHA-256 of the published bytes. Gunzips in the browser (`DecompressionStream`) if they start with `1f 8b`. Parses the kdimg header and partition table (magic, CRC32, v1 and v2 tables, as `kdimage.py`). Checks every partition's SHA-256. Nothing touches the device before all of this passes. |
| `loader` | Opens and claims the device. If `GET_CPU_INFO` reports BootROM: sends `loader_spi_nand.bin` (pinned sha256, 1000-byte pages to `0x80360000`) and `PROG_START`, then waits for the loader to re-enumerate, retrying the loader up to 3 times as k230-flash does. Skipped if the device is already in the loader. |
| `probe` | KBURN probe for SPI NAND, then `GET_INFO` (capacity, block and erase size), then capacity checks. |
| `write` | For each partition in offset order: `WRITE_LBA`, the payload padded with 0xFF to the partition size in chunks of the size the loader reported, a zero-length packet when the size is a multiple of the chunk, then the device's `WRITE DONE` acknowledgement. |
| `finish` | `KBURN_CMD_REBOOT`, then a 2 s settle, as `k230-flash --auto-reboot`. |

`erase` is never reported. k230-flash 1.4.0 sends no separate erase command (`KBURN_CMD_ERASE_LBA` is defined but unused), so the loader erases as part of `WRITE_LBA`. The page falls back to showing the raw id for any phase it does not know, and `erase` simply does not appear.

Errors are `Error`s with a `name` the page can switch on:
- `AbortError`: a `DOMException`. Abort is honoured:
  - at any point before the first partition write;
  - between loader pages (the device stays in BootROM);
  - during the write phase only after the current partition is complete. The device is then never left mid-command, and `err.partitionsWritten` lists what was written. The miner will not boot until a full flash completes.
- `ReconnectRequiredError`: the loader started, but the browser has no permission for the re-enumerated device. The page should ask the user to press Connect again and then Flash. `flash()` sees the device already in the loader stage and goes straight to `probe`.
- `ImageError`: size, SHA-256, kdimg structure or partition hash problems. Nothing was written.
- `SecurityError`: cross-origin source, or a protected USB interface class.
- `USBError`, `TimeoutError`, `DeviceError`: transfer failures and device-reported errors, including the device's own reason text.

## Protocol fidelity

The module ports k230_flash_py 1.4.0 (`burners.py`, `usb_utils.py`, `api.py`, `kdimage.py`, `kdimg_utils.py`): the same requests, packet layout, chunking, zero-length packets, NOP drain before each command, and timeouts. There are a few deliberate differences, none of them visible on the wire:

- **Hash order:** all partition hashes are checked before the device is touched. k230-flash checks each one just before writing it.
- **Re-enumeration:** after `PROG_START`, WebUSB cannot list devices this page has no permission for. If the K230 has no USB serial number, its permission ends when it disconnects (WebUSB spec, "remove an allowed USB device"), so the new device cannot be found without the user picking it again.
- **Read timeouts:** WebUSB transfers cannot time out or be cancelled. A command that times out is fatal, and the user must power-cycle the miner. A drain read that times out stays pending and receives the next response, which on the wire is the same as libusb's NAK-until-timeout.
- **`set_configuration`:** WebUSB `selectConfiguration()` always sends SET_CONFIGURATION and releases claims (spec), so the module re-claims after each one, at the same points where k230-flash calls `set_configuration()`.

## Tests (no hardware)

```
webflasher/test/run_all.sh STOCK.kdimg IMAGE.kdimg IMAGE.kdimg.gz OUTDIR [python-with-k230-flash-1.4.0]
```

1. `run_py.py` runs the real k230-flash 1.4.0 package (`api.flash_kdimg(..., media_type="SPI_NAND", auto_reboot=True)`, the same as `k230-flash -m SPI_NAND --auto-reboot`). It uses a simulated K230 (`fake_k230.py`) behind a pyusb facade and records every completed USB transfer.
2. `run_tests.mjs` runs the module in Node against the same simulated device behind a fake `navigator.usb` (`fake_k230.mjs`, same behaviour and log format). It checks:
   - **Transfer logs:** the module's log must equal k230-flash's byte for byte. The log records every control request with its fields, plus every bulk payload (in full up to 64 bytes, by SHA-256 above that).
   - **Flash contents:** the final simulated flash must also equal an independent computation from the kdimg.
   - **Other cases:**
     - wrong SHA-256, wrong size, a corrupted partition payload, and a broken header CRC (each must make no USB transfer at all);
     - cross-origin URL refused, same-origin URL accepted;
     - abort before start and during write;
     - the reconnect path, and phase order;
     - exactly three exports.

The device model's unknowns (CPU-info strings, the loader's IN endpoint, chunk size, block size) are stand-ins in `fake-device.json`. The comparison shows that the module does what k230-flash does with the same device. It cannot show what the real device does.

## Not verified on hardware

- Whether Chrome lets the page claim the BootROM interface. A protected class (HID, mass storage and so on) would be refused. The class is not known yet.
- Windows needs the WinUSB driver (Zadig) for `29F1:0230`, possibly once more after the loader re-enumerates. Linux needs a udev rule. macOS should need nothing.
- **Re-enumeration:** whether the loader keeps the same VID:PID (k230-flash assumes it does) and whether it has a serial number. With no serial number, every flash needs a second Connect click after the loader starts. Before raising `ReconnectRequiredError`, the module waits 15 s for the loader stage and then 5 s for a fallback to BootROM (k230-flash's timeouts), so the page should say something during that time.
- **Timing:**
  - the 1000 ms command and 15 s chunk timeouts under Chrome's USB stack;
  - whether a zero-length `transferOut` really produces a ZLP on every OS;
  - throughput, since writes are sequential and unpipelined, as in k230-flash;
  - the 2 s reboot settle.
- **Real responses:** the actual `GET_CPU_INFO` strings, chunk sizes, and the reboot behaviour.
