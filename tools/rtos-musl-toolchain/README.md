# rtos_core musl toolchain

rtos_core runs on the K230 RT-Smart big core and must be built with a musl
RISC-V toolchain. The glibc `riscv64-linux-gnu-gcc` produces a binary that
does not start under RT-Smart.

## Toolchain

- Source: Kendryte download server, https://download.kendryte.com/k230/toolchain/
- Archive: `riscv64-unknown-linux-musl-rv64imafdcv-lp64d-20221120.tar.bz2`
  (sha256 `ed3202a2a23ad9275ba5bf9915bc678c721e0049f86d916e7af3a88ea41d6b19`)
- Compiler: `riscv64-unknown-linux-musl-gcc (GCC) 12.0.1 20220505 (prerelease)`,
  the same GCC version string in the `.comment` section of the shipped
  rtos_core.elf.
- The newer `..._rtt_244762.tar.bz2` on the same server is GCC 13.2.0 and was
  not used.

Fetch it with `bash fetch-toolchain.sh [dest]`, then:

```
export PATH=<dest>/riscv64-linux-musleabi_for_x86_64-pc-linux-gnu/bin:$PATH
cd rtos_core
bash tools/install_sdk.sh     # slave libipcmsg_slave.a, not committed
make
```

## Reproducibility against the shipped elf

The unmodified source (4f7b882) rebuilt with this toolchain is **not**
byte-identical to the shipped rtos_core.elf:

| File | Size | sha256 |
|---|---|---|
| shipped (14-rc1) | 522,344 | 521d1718...e9591 |
| rebuilt, unmodified | 523,120 | ca297915...86fe |

Differences:

1. **Loaded code**: `.text` differs in 10 bytes, all in the musl libc stubs
   `syscall_timer_create`, `syscall_timer_settime`, `syscall_timer_gettime`,
   `syscall_timer_getoverrun` and `syscall_timer_delete`. Each stub loads a
   syscall number into a0:
   - shipped: 157, 159, 160, 161, 158
   - rebuilt: 111, 113, 114, 115, 112
   The `syscall_table` entries that point at these stubs are identical, and
   every other stub in the 400-entry table loads the same number. The
   shipped elf's libgcc debug paths say `/builds/canaan-creative/riscv-toolchain`;
   this toolchain's say `/builds/alliance/risc-v-toolchain`. So the shipped
   elf was linked with Canaan's own build of the same GCC version, whose
   musl has different RT-Smart numbers for the POSIX timer calls. Nothing in
   rtos_core or the slave libipcmsg references these stubs (no code branch,
   no loaded data pointer), so they are dead code in this binary.
2. **Debug info only**: `.debug_info`, `.debug_line`, `.debug_str` and
   `.debug_line_str` differ because of those toolchain build paths.
3. Program headers, all other allocated sections, and the symbol table
   (value, size, type, binding, section, name) are identical.

Rebuilding the unmodified source twice in two directories gives two files
that differ only in `.debug_info` and `.debug_str` (absolute build path).

## rc2 elf

The ipc6.log rotate fix built with this toolchain:
`dddaa89d13fbedad85a6e167e5f7d860c0708aebedafd9b7634b0cd69dc310e0`.
Compared with the unmodified rebuild it adds `ipc6_log_rotate`,
`ipc6_log_size_bytes`, `rename`, `dup2`, `stat` and `unlink`, and drops
`ftruncate` and `fseek`. It is embedded in the rc2 minerd.

See SHA256SUMS in this directory.
