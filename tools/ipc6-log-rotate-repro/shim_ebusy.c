/* LD_PRELOAD shim: every rename family call fails with EBUSY, like the
 * rename of a fresh file over the open /sharefs/ipc6.log did on the Nano. */
#define _GNU_SOURCE
#include <errno.h>
#include <stdio.h>

int rename(const char *a, const char *b) { (void)a; (void)b; errno = EBUSY; return -1; }
int renameat(int x, const char *a, int y, const char *b) { (void)x; (void)a; (void)y; (void)b; errno = EBUSY; return -1; }
int renameat2(int x, const char *a, int y, const char *b, unsigned f) { (void)x; (void)a; (void)y; (void)b; (void)f; errno = EBUSY; return -1; }
