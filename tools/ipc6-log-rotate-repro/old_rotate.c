/* The .14 rtos_core rotation (open fresh file, rename over the log, dup2),
 * transplanted to a host so the EBUSY shim can show what it does there.
 * usage: old_rotate LOG ROT */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

int main(int argc, char **argv)
{
	FILE *fp;
	int nfd;

	if (argc < 3)
		return 2;
	fp = fopen(argv[1], "a");
	if (!fp)
		return 1;
	nfd = open(argv[2], O_WRONLY | O_CREAT | O_TRUNC | O_APPEND, 0640);
	if (nfd < 0 || rename(argv[2], argv[1]) != 0) {
		printf("old rotate: rename failed, errno=%d (%s)\n", errno, strerror(errno));
		unlink(argv[2]);
		return 1;
	}
	printf("old rotate: ok\n");
	(void)dup2(nfd, fileno(fp));
	return 0;
}
