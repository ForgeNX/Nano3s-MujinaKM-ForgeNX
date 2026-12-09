/* Stand-in for the Linux sharefs daemon's descriptor on ipc6.log: one
 * descriptor opened once and held, one write() per log line, no seeking.
 * Default is O_APPEND (what the device's daemon uses). --no-append opens
 * without it, as a negative control: after an in-place truncate that
 * writer keeps its old offset and leaves a hole of NUL bytes.
 *
 * usage: writer PATH LINES [--no-append]
 * Prints the last sequence number written on exit. */
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

int main(int argc, char **argv)
{
	int flags = O_WRONLY | O_CREAT | O_APPEND;
	long n, i;
	char buf[160];
	int fd;
	struct timespec ts = { 0, 200000 };

	if (argc < 3)
		return 2;
	if (argc > 3 && strcmp(argv[3], "--no-append") == 0)
		flags &= ~O_APPEND;
	n = atol(argv[2]);
	fd = open(argv[1], flags, 0640);
	if (fd < 0) {
		perror("open");
		return 1;
	}
	for (i = 0; i < n; i++) {
		int len = snprintf(buf, sizeof buf,
				   "STATUS ghsmm=6175 ghsspd=6090 seq=%010ld pad=0123456789abcdef0123456789abcdef\n", i);
		if (write(fd, buf, len) != len) {
			perror("write");
			return 1;
		}
		if (i % 32 == 0)
			nanosleep(&ts, NULL);
	}
	printf("writer: last seq %ld\n", n - 1);
	return 0;
}
