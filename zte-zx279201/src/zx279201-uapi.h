/* SPDX-License-Identifier: GPL-2.0-only WITH Linux-syscall-note */
#ifndef _UAPI_ZX279201_H
#define _UAPI_ZX279201_H

#include <linux/ioctl.h>
#include <linux/types.h>

/*
 * ZTE ZX279201 mini-OLT companion register & frame transport UAPI.
 *
 * Address width uses a 25-bit word address (addr & 0x01FFFFFF).
 */
#define ZX279201_ADDR_MASK	0x01FFFFFFU
#define ZX279201_DEVICE_NAME	"zx279201"
#define ZX279201_UAPI_VERSION	4U

/* Internal TPID values for companion frame demultiplexing */
#define ZX279201_TPID_OMCI	0x0701U
#define ZX279201_TPID_ETH	0x0702U
#define ZX279201_TPID_2P5	0x0703U
#define ZX279201_TPID_LB	0x0704U

#define ZX279201_FLAG_TRANSPORT_READY	(1U << 0)
#define ZX279201_FLAG_DATAPATH_READY	(1U << 1)

#define ZX279201_MAX_FRAME_LEN	2000U

struct zx279201_info {
	__u32 version;
	__u32 flags;
	__u32 addr_mask;
	__u32 rx_queued;
};

struct zx279201_stats {
	__u64 rx_frames;
	__u64 rx_drops;
	__u64 tx_frames;
	__u64 tx_errors;
};

struct zx279201_reg_io {
	__u32 addr;
	__u32 value;
};

struct zx279201_frame {
	__u16 tpid;
	__u16 tag;
	__u32 len;
	__u8 data[ZX279201_MAX_FRAME_LEN];
};

#define ZX279201_IOC_MAGIC	'z'
#define ZX279201_IOC_GET_INFO	_IOR(ZX279201_IOC_MAGIC, 0x01, struct zx279201_info)
#define ZX279201_IOC_REG_READ	_IOWR(ZX279201_IOC_MAGIC, 0x02, struct zx279201_reg_io)
#define ZX279201_IOC_REG_WRITE	_IOW(ZX279201_IOC_MAGIC, 0x03, struct zx279201_reg_io)
#define ZX279201_IOC_GET_STATS	_IOR(ZX279201_IOC_MAGIC, 0x04, struct zx279201_stats)
#define ZX279201_IOC_TX_FRAME	_IOW(ZX279201_IOC_MAGIC, 0x05, struct zx279201_frame)
/* RX returns EAGAIN when empty. RX, writes, TX and flush require ownership. */
#define ZX279201_IOC_RX_FRAME	_IOR(ZX279201_IOC_MAGIC, 0x06, struct zx279201_frame)
/* Idempotent claim, exclusive until the owning file description closes. */
#define ZX279201_IOC_CLAIM	_IO(ZX279201_IOC_MAGIC, 0x07)
/*
 * Synchronously purge offloaded flows referencing this GEM (1..4094).
 * Returns 0 only after matching hardware entries are invalidated; returns a
 * negative errno (e.g. -ENODEV or -ETIMEDOUT) if unbound or purge fails.
 */
#define ZX279201_IOC_FLUSH_GEM	_IOW(ZX279201_IOC_MAGIC, 0x08, __u16)

#endif /* _UAPI_ZX279201_H */
