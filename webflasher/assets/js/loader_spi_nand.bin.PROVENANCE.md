# loader_spi_nand.bin

The SPI-NAND flashing loader that k230-flasher.js sends to the K230 BootROM. It is unchanged from Kendryte's k230_flash_py 1.4.0 and is MIT licensed (see LICENSE.k230_flash_py, Copyright (c) 2025 Canaan INC.).

| | |
|---|---|
| file | `loader_spi_nand.bin` |
| size | 427000 bytes |
| sha256 | `685215d34c1567e39f919b8dfd462e276c167061293bbce74fcfd62d28bb9c1f` |
| git blob | `ddc82b81f2cd4e327826c4f7767c8f07533f1efd` |
| upstream path | `src/k230_flash/loaders/loader_spi_nand.bin` in https://github.com/kendryte/k230_flash_py at tag `v1.4.0` (`887c75fd6ab942f82b88260f24c8c2dc5228e646`), same blob on `main` |
| PyPI | `k230_flash-1.4.0-py3-none-any.whl`, sha256 `bf74aac93446647a28a54cf5b9aef6636d685fe78e71934325c6bc696ea8d590` (contains the same file) |
| load address | `0x80360000` (k230-flash `DEFAULT_LOADER_ADDRESS`) |

k230-flasher.js pins the size and sha256 above and refuses to start if the file it fetches differs.

To check:

```
sha256sum loader_spi_nand.bin
git hash-object loader_spi_nand.bin
```
