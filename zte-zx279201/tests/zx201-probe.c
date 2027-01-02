// SPDX-License-Identifier: GPL-2.0-only
#include <errno.h>
#include <fcntl.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#include "../src/zx279201-uapi.h"

_Static_assert(ZX279201_UAPI_VERSION == 4, "unexpected UAPI revision");
_Static_assert(sizeof(struct zx279201_info) == 16, "info layout");
_Static_assert(sizeof(struct zx279201_stats) == 32, "stats layout");
_Static_assert(sizeof(struct zx279201_reg_io) == 8, "register I/O layout");
_Static_assert(sizeof(struct zx279201_frame) == 2008, "frame layout");
_Static_assert(offsetof(struct zx279201_frame, data) == 8, "frame payload offset");
_Static_assert(ZX279201_IOC_CLAIM == 0x7a07, "claim ioctl encoding");
_Static_assert(ZX279201_IOC_FLUSH_GEM == 0x40027a08, "flush ioctl encoding");

int main(int argc, char **argv)
{
	const char *dev = "/dev/zx279201";
	struct zx279201_info info;
	struct zx279201_stats stats;
	int fd;
	int i;

	fd = open(dev, O_RDONLY | O_CLOEXEC);
	if (fd < 0) {
		fprintf(stderr, "open %s failed: %s\n", dev, strerror(errno));
		return 1;
	}

	memset(&info, 0, sizeof(info));
	if (ioctl(fd, ZX279201_IOC_GET_INFO, &info) < 0) {
		fprintf(stderr, "GET_INFO failed: %s\n", strerror(errno));
		close(fd);
		return 1;
	}
	printf("info: version=%u flags=0x%x addr_mask=0x%x rx_queued=%u\n",
	       info.version, info.flags, info.addr_mask, info.rx_queued);
	if (info.version != ZX279201_UAPI_VERSION) {
		fprintf(stderr, "unexpected UAPI revision (expected %u)\n",
			ZX279201_UAPI_VERSION);
		close(fd);
		return 1;
	}

	memset(&stats, 0, sizeof(stats));
	if (ioctl(fd, ZX279201_IOC_GET_STATS, &stats) < 0) {
		fprintf(stderr, "GET_STATS failed: %s\n", strerror(errno));
		close(fd);
		return 1;
	}
	printf("stats: rx=%llu rx_drops=%llu tx=%llu tx_errors=%llu\n",
	       (unsigned long long)stats.rx_frames,
	       (unsigned long long)stats.rx_drops,
	       (unsigned long long)stats.tx_frames,
	       (unsigned long long)stats.tx_errors);

	for (i = 1; i < argc; i++) {
		struct zx279201_reg_io req;
		char *end = NULL;
		unsigned long addr = strtoul(argv[i], &end, 0);

		if (!end || *end != '\0') {
			fprintf(stderr, "invalid addr: %s\n", argv[i]);
			continue;
		}
		req.addr = (uint32_t)addr;
		req.value = 0;
		if (ioctl(fd, ZX279201_IOC_REG_READ, &req) < 0) {
			fprintf(stderr, "READ 0x%07x failed: %s\n",
				req.addr, strerror(errno));
		} else {
			printf("REG 0x%07x = 0x%08x\n", req.addr, req.value);
		}
	}

	close(fd);
	return 0;
}
