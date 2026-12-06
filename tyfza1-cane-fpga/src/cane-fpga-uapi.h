/* SPDX-License-Identifier: GPL-2.0-only WITH Linux-syscall-note */
#ifndef TYFZA1_CANE_FPGA_UAPI_H
#define TYFZA1_CANE_FPGA_UAPI_H

#include <linux/ioctl.h>
#include <linux/types.h>

/* Version 1: inline fixed-width structs, no native pointers; identical
 * native/compat ABI. Reserved fields must be zero.
 *
 * Direct and indirect 32-bit Cane FPGA register access over MDIO Clause-22.
 * Indirect GPON MAC table windows (0x40400..0x4047f, 0x40800..0x408ff,
 * 0x41000..0x417ff) are serialized atomically with 0x40040 ready polling
 * and readback register fetch inside the kernel mutex.
 */
struct cane_fpga_reg {
	__u32 addr;
	__u32 val;
};

#define CANE_FPGA_IOC_READ		_IOWR('F', 1, struct cane_fpga_reg)
#define CANE_FPGA_IOC_WRITE		_IOW ('F', 2, struct cane_fpga_reg)

/* Live GPIO and hardware status snapshot (no sysfs GPIO or /dev/mem needed). */
#define CANE_FPGA_STATUS_INIT_B		(1U << 0)
#define CANE_FPGA_STATUS_DONE		(1U << 1)
#define CANE_FPGA_STATUS_HAS_SPI	(1U << 2)
#define CANE_FPGA_STATUS_HAS_CAL_NVMEM	(1U << 3)
#define CANE_FPGA_STATUS_LOADING	(1U << 4)
#define CANE_FPGA_STATUS_ASIC		(1U << 5)

struct cane_fpga_status {
	__u32 flags;
	__u32 fpga_version;
	__u32 reserved[2];
};

#define CANE_FPGA_IOC_GET_STATUS	_IOR ('F', 3, struct cane_fpga_status)

/* Post-authentication PROG_B / ASIC reset pulse via gpiod.
 * low_ms: 1..=1000 ms; settle_ms: 0..=2000 ms.
 */
struct cane_fpga_reset_pulse {
	__u32 low_ms;
	__u32 settle_ms;
	__u32 reserved[2];
};

#define CANE_FPGA_IOC_RESET_PULSE	_IOW ('F', 4, struct cane_fpga_reset_pulse)

/* Streamed DW-SPI0 bitstream loading session:
 *   1. ioctl(fd, CANE_FPGA_IOC_LOAD_BEGIN, &begin)
 *      If !(flags & CANE_FPGA_LOAD_FORCE) and FPGA is already programmed
 *      (DONE=1 and version==0x24022300), sets already_loaded=1 and returns 0
 *      without disturbing SPI pinmux or running hardware.
 *   2. write(fd, chunk, len) repeatedly to stream bitstream bytes over DW-SPI0.
 *   3. ioctl(fd, CANE_FPGA_IOC_LOAD_END, &end) clocks trailing 0xff bytes,
 *      disables DW-SPI0, waits for DONE=1, and returns the live FPGA version.
 * Closing the file descriptor aborts any unfinished loading session safely.
 */
#define CANE_FPGA_LOAD_FORCE		(1U << 0)

struct cane_fpga_load_begin {
	__u32 flags;
	__u32 already_loaded;	/* output: 1 if skipped (already ready) */
	__u32 fpga_version;	/* output: version observed if already_loaded */
	__u32 reserved;
};

struct cane_fpga_load_end {
	__u32 bytes_loaded;	/* output: total bytes streamed */
	__u32 fpga_version;	/* output: version read back after DONE */
	__u32 flags;		/* output: CANE_FPGA_STATUS_* snapshot */
	__u32 reserved;
};

#define CANE_FPGA_IOC_LOAD_BEGIN	_IOWR('F', 5, struct cane_fpga_load_begin)
#define CANE_FPGA_IOC_LOAD_END		_IOR ('F', 6, struct cane_fpga_load_end)

/* Read the DTS nvmem "calibration" cell (OLT BOSA factory table, <= 1024 B). */
#define CANE_FPGA_CAL_MAX_BYTES		1024

struct cane_fpga_calibration {
	__u32 length;		/* output: valid bytes copied into data[] */
	__u32 reserved[3];
	__u8  data[CANE_FPGA_CAL_MAX_BYTES];
};

#define CANE_FPGA_IOC_READ_CAL		_IOR ('F', 7, struct cane_fpga_calibration)

#endif
