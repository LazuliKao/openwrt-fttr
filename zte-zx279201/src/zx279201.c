// SPDX-License-Identifier: GPL-2.0-only
/*
 * Out-of-tree driver for the ZTE ZX279201 mini-OLT companion chip on
 * supported ZX279201 mini-OLT boards.
 *
 * Ownership model:
 *   - immortalwrt-wen's zx279132_eth owns SSP0, chip201 reset, chip201_gpio,
 *     and the companion MAC port (sport=5).
 *   - This module exposes /dev/zx279201 for locked 25-bit register access and
 *     private-TPID (0x0701 OMCI / 0x0702 FTTR data) frame Rx/Tx.
 *   - When netdev `fttr0` is UP, 0x0702 data frames flow directly between
 *     `fttr0` (802.1Q VLAN ID == GEM port ID, e.g. 256..271) and the
 *     companion port via the lockless NAPI/SKB fastpath while preserving
 *     inner 802.1Q tags. When `fttr0` is DOWN, 0x0702 frames remain available
 *     on the /dev/zx279201 RX FIFO for probes.
 *   - Downlink optical control (UX3326 on I2C1 @ 0x60) stays outside uplink
 *     BOSA code.
 */

#include <linux/atomic.h>
#include <linux/capability.h>
#include <linux/etherdevice.h>
#include <linux/fs.h>
#include <linux/if_ether.h>
#include <linux/if_vlan.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/netdevice.h>
#include <linux/percpu.h>
#include <linux/poll.h>
#include <linux/skbuff.h>
#include <linux/slab.h>
#include <linux/spinlock.h>
#include <linux/string.h>
#include <linux/u64_stats_sync.h>
#include <linux/uaccess.h>
#include <linux/wait.h>
#include <linux/zx279132_miniolt.h>

#include "zx279201-uapi.h"

#define ZX279201_RX_RING_SIZE	64U
#define ZX279201_NETDEV_NAME	"fttr0"
#define ZX279201_OPT_TX_DIS	0x00004400U
#define ZX279201_DTX_TX_CFG	0x00030400U
#define ZX279201_DBA_CBAC	0x00030a44U

struct zx279201_pcpu_stats {
	u64 rx_frames;
	u64 rx_drops;
	u64 tx_frames;
	u64 tx_errors;
	struct u64_stats_sync syncp;
};

struct zx279201_rx_entry {
	u16 tpid;
	u16 tag;
	u32 len;
	u8 data[ZX279201_MAX_FRAME_LEN];
};

struct zx279201_state {
	spinlock_t rx_lock;
	wait_queue_head_t rx_wq;
	struct mutex tx_ioctl_lock;
	struct mutex rx_ioctl_lock;
	struct mutex owner_lock;
	bool needs_park;
	bool needs_flush;
	struct zx279201_frame *tx_ioctl_buf;
	struct zx279201_frame *rx_ioctl_buf;
	u32 rx_ioctl_dirty_len;
	struct zx279201_rx_entry *rx_ring;
	u32 rx_head;
	u32 rx_tail;
	u32 rx_count;
	struct file *rx_reader;
	struct net_device *ndev;
	/* Low-rate /dev/zx279201 ioctl and FIFO counters only. */
	atomic64_t rx_frames;
	atomic64_t rx_drops;
	atomic64_t tx_frames;
	atomic64_t tx_errors;
};

static struct zx279201_state g_zx201;
static DEFINE_PER_CPU(struct zx279201_pcpu_stats, zx279201_pcpu_stats);

static bool zx279201_tpid_valid(u16 tpid)
{
	return tpid == ZX279201_TPID_OMCI ||
	       tpid == ZX279201_TPID_ETH ||
	       tpid == ZX279201_TPID_2P5 ||
	       tpid == ZX279201_TPID_LB;
}

static bool zx279201_want_rx_skb(void *priv, u16 tpid)
{
	struct zx279201_state *st = priv;
	struct net_device *ndev;

	if (!st || !READ_ONCE(st->rx_reader) || tpid != ZX279201_TPID_ETH)
		return false;

	ndev = READ_ONCE(st->ndev);
	return ndev && netif_running(ndev);
}

static void zx279201_rx_data_skb(void *priv, struct napi_struct *napi,
				 struct sk_buff *skb, u16 tpid, u16 tag)
{
	struct zx279201_state *st = priv;
	struct net_device *ndev = st ? READ_ONCE(st->ndev) : NULL;
	struct zx279201_pcpu_stats *pcpu;
	unsigned int rx_len;

	(void)tpid;

	if (unlikely(!ndev || !READ_ONCE(st->rx_reader) ||
		     !netif_running(ndev) || !skb)) {
		if (skb)
			napi_consume_skb(skb, 1);
		if (ndev)
			DEV_STATS_INC(ndev, rx_dropped);
		pcpu = get_cpu_ptr(&zx279201_pcpu_stats);
		u64_stats_update_begin(&pcpu->syncp);
		pcpu->rx_drops++;
		u64_stats_update_end(&pcpu->syncp);
		put_cpu_ptr(&zx279201_pcpu_stats);
		return;
	}

	rx_len = skb->len;
	skb->protocol = eth_type_trans(skb, ndev);
	__vlan_hwaccel_put_tag(skb, htons(ETH_P_8021Q), tag);
	skb->ip_summed = CHECKSUM_NONE;

	dev_sw_netstats_rx_add(ndev, rx_len);
	pcpu = get_cpu_ptr(&zx279201_pcpu_stats);
	u64_stats_update_begin(&pcpu->syncp);
	pcpu->rx_frames++;
	u64_stats_update_end(&pcpu->syncp);
	put_cpu_ptr(&zx279201_pcpu_stats);

	napi_gro_receive(napi, skb);
}

static bool zx279201_rx_frame(void *priv, const u8 *frame, unsigned int len,
			      u16 tpid, u16 tag)
{
	struct zx279201_state *st = priv;
	struct zx279201_rx_entry *slot;
	unsigned long flags;

	if (!st || !st->rx_ring || !frame || !zx279201_tpid_valid(tpid))
		return false;

	if (len > ZX279201_MAX_FRAME_LEN) {
		atomic64_inc(&st->rx_drops);
		return true;
	}

	spin_lock_irqsave(&st->rx_lock, flags);
	if (!st->rx_reader) {
		spin_unlock_irqrestore(&st->rx_lock, flags);
		return true;
	}
	if (st->rx_count >= ZX279201_RX_RING_SIZE) {
		spin_unlock_irqrestore(&st->rx_lock, flags);
		atomic64_inc(&st->rx_drops);
		return true;
	}

	slot = &st->rx_ring[st->rx_head];
	slot->tpid = tpid;
	slot->tag = tag;
	slot->len = len;
	memcpy(slot->data, frame, len);
	st->rx_head = (st->rx_head + 1U) % ZX279201_RX_RING_SIZE;
	st->rx_count++;
	spin_unlock_irqrestore(&st->rx_lock, flags);

	atomic64_inc(&st->rx_frames);
	wake_up_interruptible(&st->rx_wq);
	return true;
}

static bool zx279201_is_fttr_netdev(void *priv, const struct net_device *dev)
{
	struct zx279201_state *st = priv;
	struct net_device *ndev = st ? READ_ONCE(st->ndev) : NULL;

	/*
	 * Pure device-identity check (matching lan1..4/pon0). Do not gate on
	 * netif_running(ndev), otherwise DOWN/UNREGISTER events, TC block
	 * unbind, and indr-block exclusion fail when fttr0 is administratively
	 * down. Runtime admission is enforced by zx279201_lookup_offload_gem().
	 */
	return ndev && dev == ndev;
}

static bool zx279201_lookup_offload_gem(void *priv, u16 gem_id)
{
	struct zx279201_state *st = priv;
	struct net_device *ndev = st ? READ_ONCE(st->ndev) : NULL;
	struct net_device *vdev;

	if (!ndev || !READ_ONCE(st->rx_reader) || !netif_running(ndev) ||
	    !gem_id || gem_id >= VLAN_VID_MASK)
		return false;

	/* Invoked under RCU read lock by zx279132_np_offload. */
	vdev = __vlan_find_dev_deep_rcu(ndev, htons(ETH_P_8021Q), gem_id);
	return vdev && netif_running(vdev) && netif_carrier_ok(vdev);
}

static void zx279201_account_hw_stats(void *priv, u16 rx_gem, u16 tx_gem,
				      u64 pkts, u64 bytes)
{
	struct zx279201_state *st = priv;
	struct net_device *ndev = st ? READ_ONCE(st->ndev) : NULL;
	struct zx279201_pcpu_stats *pcpu;
	struct pcpu_sw_netstats *tstats;

	if (!ndev || (!pkts && !bytes))
		return;

	/* Disable BH so process-context updates cannot race NAPI on the same CPU. */
	local_bh_disable();
	tstats = this_cpu_ptr(ndev->tstats);
	pcpu = this_cpu_ptr(&zx279201_pcpu_stats);
	u64_stats_update_begin(&tstats->syncp);
	u64_stats_update_begin(&pcpu->syncp);
	if (rx_gem) {
		u64_stats_add(&tstats->rx_packets, pkts);
		u64_stats_add(&tstats->rx_bytes, bytes);
		pcpu->rx_frames += pkts;
	}
	if (tx_gem) {
		u64_stats_add(&tstats->tx_packets, pkts);
		u64_stats_add(&tstats->tx_bytes, bytes);
		pcpu->tx_frames += pkts;
	}
	u64_stats_update_end(&pcpu->syncp);
	u64_stats_update_end(&tstats->syncp);
	local_bh_enable();
}

static void zx279201_set_tx_queue(void *priv, bool stop)
{
	struct zx279201_state *st = priv;
	struct net_device *ndev = st ? READ_ONCE(st->ndev) : NULL;

	if (!ndev)
		return;

	if (stop)
		netif_stop_queue(ndev);
	else if (netif_running(ndev) && netif_queue_stopped(ndev))
		netif_wake_queue(ndev);
}

static int zx279201_net_open(struct net_device *ndev)
{
	if (zx279132_eth_miniolt_bound(&g_zx201))
		netif_carrier_on(ndev);
	else
		netif_carrier_off(ndev);
	netif_start_queue(ndev);
	return 0;
}

static int zx279201_net_stop(struct net_device *ndev)
{
	int ret;

	netif_stop_queue(ndev);
	netif_carrier_off(ndev);
	ret = zx279132_eth_miniolt_offload_flush(&g_zx201,
						 ZX279132_MINIOLT_FLUSH_ALL);
	if (ret && ret != -ENODEV)
		netdev_err(ndev, "failed to flush FTTR offload flows on stop: %d\n",
			   ret);
	return 0;
}

static void zx279201_account_tx_drop(struct net_device *ndev)
{
	struct zx279201_pcpu_stats *pcpu;

	DEV_STATS_INC(ndev, tx_dropped);
	pcpu = get_cpu_ptr(&zx279201_pcpu_stats);
	u64_stats_update_begin(&pcpu->syncp);
	pcpu->tx_errors++;
	u64_stats_update_end(&pcpu->syncp);
	put_cpu_ptr(&zx279201_pcpu_stats);
}

static netdev_tx_t zx279201_net_xmit(struct sk_buff *skb,
				     struct net_device *ndev)
{
	struct zx279201_pcpu_stats *pcpu;
	bool replace_outer_vlan = false;
	bool dropped = false;
	unsigned int orig_len;
	netdev_tx_t tx_ret;
	u16 tag;

	if (unlikely(!READ_ONCE(g_zx201.rx_reader))) {
		zx279201_account_tx_drop(ndev);
		dev_kfree_skb_any(skb);
		return NETDEV_TX_OK;
	}

	if (skb_vlan_tag_present(skb)) {
		tag = skb_vlan_tag_get_id(skb);
	} else if (skb->len >= ETH_HLEN + VLAN_HLEN) {
		const __be16 *proto_ptr, *tci_ptr;
		__be16 proto_buf, tci_buf;

		proto_ptr = skb_header_pointer(skb, 2 * ETH_ALEN,
					       sizeof(proto_buf), &proto_buf);
		if (!proto_ptr || *proto_ptr != htons(ETH_P_8021Q)) {
			zx279201_account_tx_drop(ndev);
			dev_kfree_skb_any(skb);
			return NETDEV_TX_OK;
		}
		tci_ptr = skb_header_pointer(skb, 2 * ETH_ALEN + 2,
					     sizeof(tci_buf), &tci_buf);
		if (!tci_ptr) {
			zx279201_account_tx_drop(ndev);
			dev_kfree_skb_any(skb);
			return NETDEV_TX_OK;
		}
		tag = ntohs(*tci_ptr) & VLAN_VID_MASK;
		replace_outer_vlan = true;
	} else {
		/* fttr0 is an 802.1Q trunk keyed by GEM port ID. */
		zx279201_account_tx_drop(ndev);
		dev_kfree_skb_any(skb);
		return NETDEV_TX_OK;
	}

	orig_len = skb->len - (replace_outer_vlan ? VLAN_HLEN : 0U);
	tx_ret = zx279132_eth_miniolt_xmit_skb(skb, ZX279201_TPID_ETH, tag,
					       replace_outer_vlan, &dropped);
	if (tx_ret == NETDEV_TX_BUSY)
		return NETDEV_TX_BUSY;

	if (unlikely(dropped)) {
		zx279201_account_tx_drop(ndev);
		return NETDEV_TX_OK;
	}

	dev_sw_netstats_tx_add(ndev, 1, orig_len);
	pcpu = get_cpu_ptr(&zx279201_pcpu_stats);
	u64_stats_update_begin(&pcpu->syncp);
	pcpu->tx_frames++;
	u64_stats_update_end(&pcpu->syncp);
	put_cpu_ptr(&zx279201_pcpu_stats);
	return NETDEV_TX_OK;
}

static const struct net_device_ops zx279201_netdev_ops = {
	.ndo_open = zx279201_net_open,
	.ndo_stop = zx279201_net_stop,
	.ndo_start_xmit = zx279201_net_xmit,
	.ndo_setup_tc = zx279132_eth_miniolt_setup_tc,
};

static const struct zx279132_miniolt_ops zx279201_miniolt_ops = {
	.rx_frame = zx279201_rx_frame,
	.want_rx_skb = zx279201_want_rx_skb,
	.rx_data_skb = zx279201_rx_data_skb,
	.set_tx_queue = zx279201_set_tx_queue,
	.is_fttr_netdev = zx279201_is_fttr_netdev,
	.lookup_offload_gem = zx279201_lookup_offload_gem,
	.account_hw_stats = zx279201_account_hw_stats,
};

static void zx279201_collect_stats(struct zx279201_stats *stats)
{
	int cpu;

	stats->rx_frames = atomic64_read(&g_zx201.rx_frames);
	stats->rx_drops = atomic64_read(&g_zx201.rx_drops);
	stats->tx_frames = atomic64_read(&g_zx201.tx_frames);
	stats->tx_errors = atomic64_read(&g_zx201.tx_errors);

	for_each_possible_cpu(cpu) {
		const struct zx279201_pcpu_stats *pcpu =
			per_cpu_ptr(&zx279201_pcpu_stats, cpu);
		unsigned int start;
		u64 rx_f, rx_d, tx_f, tx_e;

		do {
			start = u64_stats_fetch_begin(&pcpu->syncp);
			rx_f = pcpu->rx_frames;
			rx_d = pcpu->rx_drops;
			tx_f = pcpu->tx_frames;
			tx_e = pcpu->tx_errors;
		} while (u64_stats_fetch_retry(&pcpu->syncp, start));

		stats->rx_frames += rx_f;
		stats->rx_drops += rx_d;
		stats->tx_frames += tx_f;
		stats->tx_errors += tx_e;
	}
}

static long zx279201_do_ioctl(struct file *file, unsigned int cmd,
			   unsigned long arg)
{
	void __user *uarg = (void __user *)arg;

	switch (cmd) {
	case ZX279201_IOC_GET_INFO: {
		struct zx279201_info info;
		unsigned long flags;
		u32 flags_bits = 0;

		if (zx279132_eth_chip201_present())
			flags_bits |= ZX279201_FLAG_TRANSPORT_READY;
		if (zx279132_eth_miniolt_bound(&g_zx201))
			flags_bits |= ZX279201_FLAG_DATAPATH_READY;

		spin_lock_irqsave(&g_zx201.rx_lock, flags);
		info.rx_queued = g_zx201.rx_count;
		spin_unlock_irqrestore(&g_zx201.rx_lock, flags);

		info.version = ZX279201_UAPI_VERSION;
		info.flags = flags_bits;
		info.addr_mask = ZX279201_ADDR_MASK;

		if (copy_to_user(uarg, &info, sizeof(info)))
			return -EFAULT;
		return 0;
	}
	case ZX279201_IOC_GET_STATS: {
		struct zx279201_stats stats;

		zx279201_collect_stats(&stats);
		if (copy_to_user(uarg, &stats, sizeof(stats)))
			return -EFAULT;
		return 0;
	}
	case ZX279201_IOC_REG_READ: {
		struct zx279201_reg_io req;
		u32 val = 0;
		int ret;

		if (copy_from_user(&req, uarg, sizeof(req)))
			return -EFAULT;
		if (req.addr & ~ZX279201_ADDR_MASK)
			return -EINVAL;

		ret = zx279132_eth_chip201_read(req.addr, &val);
		if (ret)
			return ret;

		req.value = val;
		if (copy_to_user(uarg, &req, sizeof(req)))
			return -EFAULT;
		return 0;
	}
	case ZX279201_IOC_REG_WRITE: {
		struct zx279201_reg_io req;

		if (copy_from_user(&req, uarg, sizeof(req)))
			return -EFAULT;
		if (req.addr & ~ZX279201_ADDR_MASK)
			return -EINVAL;

		g_zx201.needs_park = true;
		return zx279132_eth_chip201_write(req.addr, req.value);
	}
	case ZX279201_IOC_TX_FRAME: {
		struct zx279201_frame *req;
		size_t hdr_len = offsetof(struct zx279201_frame, data);
		int ret;

		if (mutex_lock_interruptible(&g_zx201.tx_ioctl_lock))
			return -ERESTARTSYS;
		req = g_zx201.tx_ioctl_buf;
		if (!req) {
			mutex_unlock(&g_zx201.tx_ioctl_lock);
			return -ENODEV;
		}

		if (copy_from_user(req, uarg, hdr_len)) {
			mutex_unlock(&g_zx201.tx_ioctl_lock);
			return -EFAULT;
		}
		if (!zx279201_tpid_valid(req->tpid) ||
		    req->len < ETH_HLEN || req->len > ZX279201_MAX_FRAME_LEN) {
			mutex_unlock(&g_zx201.tx_ioctl_lock);
			return -EINVAL;
		}
		if (copy_from_user(req->data,
				   (const u8 __user *)uarg + hdr_len,
				   req->len)) {
			mutex_unlock(&g_zx201.tx_ioctl_lock);
			return -EFAULT;
		}

		ret = zx279132_eth_miniolt_xmit(req->data, req->len,
						req->tpid, req->tag);
		mutex_unlock(&g_zx201.tx_ioctl_lock);
		if (ret)
			atomic64_inc(&g_zx201.tx_errors);
		else
			atomic64_inc(&g_zx201.tx_frames);
		return ret;
	}
	case ZX279201_IOC_RX_FRAME: {
		struct zx279201_frame *resp;
		struct zx279201_rx_entry *slot;
		unsigned long flags;
		u32 frame_len;

		if (!zx279132_eth_miniolt_bound(&g_zx201))
			return -ENODEV;

		spin_lock_irqsave(&g_zx201.rx_lock, flags);
		if (g_zx201.rx_reader && g_zx201.rx_reader != file) {
			spin_unlock_irqrestore(&g_zx201.rx_lock, flags);
			return -EBUSY;
		}
		if (g_zx201.rx_count == 0) {
			spin_unlock_irqrestore(&g_zx201.rx_lock, flags);
			return -EAGAIN;
		}
		spin_unlock_irqrestore(&g_zx201.rx_lock, flags);

		if (mutex_lock_interruptible(&g_zx201.rx_ioctl_lock))
			return -ERESTARTSYS;
		resp = g_zx201.rx_ioctl_buf;
		if (!resp) {
			mutex_unlock(&g_zx201.rx_ioctl_lock);
			return -ENODEV;
		}

		spin_lock_irqsave(&g_zx201.rx_lock, flags);
		if (g_zx201.rx_reader && g_zx201.rx_reader != file) {
			spin_unlock_irqrestore(&g_zx201.rx_lock, flags);
			mutex_unlock(&g_zx201.rx_ioctl_lock);
			return -EBUSY;
		}
		if (g_zx201.rx_count == 0) {
			spin_unlock_irqrestore(&g_zx201.rx_lock, flags);
			mutex_unlock(&g_zx201.rx_ioctl_lock);
			return -EAGAIN;
		}

		slot = &g_zx201.rx_ring[g_zx201.rx_tail];
		frame_len = slot->len;
		resp->tpid = slot->tpid;
		resp->tag = slot->tag;
		resp->len = frame_len;
		memcpy(resp->data, slot->data, frame_len);
		if (g_zx201.rx_ioctl_dirty_len > frame_len)
			memset(resp->data + frame_len, 0,
			       g_zx201.rx_ioctl_dirty_len - frame_len);
		g_zx201.rx_ioctl_dirty_len = frame_len;
		g_zx201.rx_tail = (g_zx201.rx_tail + 1U) % ZX279201_RX_RING_SIZE;
		g_zx201.rx_count--;
		spin_unlock_irqrestore(&g_zx201.rx_lock, flags);

		if (copy_to_user(uarg, resp, sizeof(*resp))) {
			mutex_unlock(&g_zx201.rx_ioctl_lock);
			return -EFAULT;
		}
		mutex_unlock(&g_zx201.rx_ioctl_lock);
		return 0;
	}
	case ZX279201_IOC_FLUSH_GEM: {
		u16 gem;

		if (copy_from_user(&gem, uarg, sizeof(gem)))
			return -EFAULT;
		if (!gem || gem >= VLAN_VID_MASK)
			return -EINVAL;
		return zx279132_eth_miniolt_offload_flush(&g_zx201, gem);
	}
	default:
		return -ENOTTY;
	}
}

static int zx279201_park_reg(u32 addr, u32 clear, u32 set)
{
	u32 val;
	int ret;

	ret = zx279132_eth_chip201_read(addr, &val);
	if (ret)
		return ret;
	return zx279132_eth_chip201_write(addr, (val & ~clear) | set);
}

static int zx279201_park(void)
{
	int opt = zx279201_park_reg(ZX279201_OPT_TX_DIS, 0, BIT(0));
	int tx = zx279201_park_reg(ZX279201_DTX_TX_CFG, BIT(1), BIT(0));
	/* CBAE and SWOVR are the only writable bits; zero clears both. */
	int dba = zx279132_eth_chip201_write(ZX279201_DBA_CBAC, 0);
	u32 val;
	int ret = opt ?: tx ?: dba;

	if (ret)
		return ret;
	ret = zx279132_eth_chip201_read(ZX279201_OPT_TX_DIS, &val);
	if (ret || !(val & BIT(0)))
		return ret ?: -EIO;
	ret = zx279132_eth_chip201_read(ZX279201_DTX_TX_CFG, &val);
	if (ret || (val & GENMASK(1, 0)) != BIT(0))
		return ret ?: -EIO;
	ret = zx279132_eth_chip201_read(ZX279201_DBA_CBAC, &val);
	if (ret || (val & (BIT(8) | BIT(0))))
		return ret ?: -EIO;
	return 0;
}

static long zx279201_ioctl(struct file *file, unsigned int cmd,
			   unsigned long arg)
{
	unsigned long flags;
	long ret = 0;

	if (cmd == ZX279201_IOC_RX_FRAME) {
		/* The running ioctl pins the file; release cannot race its owner. */
		if (READ_ONCE(g_zx201.rx_reader) != file)
			return -EPERM;
		return zx279201_do_ioctl(file, cmd, arg);
	}
	if (cmd != ZX279201_IOC_CLAIM && cmd != ZX279201_IOC_REG_WRITE &&
	    cmd != ZX279201_IOC_TX_FRAME && cmd != ZX279201_IOC_FLUSH_GEM)
		return zx279201_do_ioctl(file, cmd, arg);
	if (!(file->f_mode & FMODE_WRITE) || !capable(CAP_SYS_RAWIO))
		return -EPERM;
	if (mutex_lock_interruptible(&g_zx201.owner_lock))
		return -ERESTARTSYS;
	if (cmd != ZX279201_IOC_CLAIM) {
		ret = g_zx201.rx_reader == file ?
			zx279201_do_ioctl(file, cmd, arg) : -EPERM;
	} else if (g_zx201.rx_reader && g_zx201.rx_reader != file) {
		ret = -EBUSY;
	} else if (!g_zx201.rx_reader) {
		if (!zx279132_eth_chip201_present()) {
			ret = -ENODEV;
		} else {
			if (g_zx201.needs_park) {
				ret = zx279201_park();
				if (!ret)
					g_zx201.needs_park = false;
			}
			if (!ret && g_zx201.needs_flush) {
				ret = zx279132_eth_miniolt_offload_flush(
					&g_zx201, ZX279132_MINIOLT_FLUSH_ALL);
				if (!ret || ret == -ENODEV) {
					g_zx201.needs_flush = false;
					ret = 0;
				}
			}
		}
		if (!ret) {
			spin_lock_irqsave(&g_zx201.rx_lock, flags);
			g_zx201.rx_head = 0;
			g_zx201.rx_tail = 0;
			g_zx201.rx_count = 0;
			WRITE_ONCE(g_zx201.rx_reader, file);
			spin_unlock_irqrestore(&g_zx201.rx_lock, flags);
		}
	}
	mutex_unlock(&g_zx201.owner_lock);
	return ret;
}

static __poll_t zx279201_poll(struct file *file, poll_table *wait)
{
	__poll_t mask = 0;
	unsigned long flags;

	poll_wait(file, &g_zx201.rx_wq, wait);

	if (!zx279132_eth_miniolt_bound(&g_zx201))
		return EPOLLHUP | EPOLLERR;

	spin_lock_irqsave(&g_zx201.rx_lock, flags);
	if (g_zx201.rx_reader != file)
		mask = EPOLLERR;
	else if (g_zx201.rx_count > 0)
		mask = EPOLLIN | EPOLLRDNORM;
	spin_unlock_irqrestore(&g_zx201.rx_lock, flags);

	return mask;
}

static int zx279201_release(struct inode *inode, struct file *file)
{
	unsigned long flags;
	bool was_owner = false;

	mutex_lock(&g_zx201.owner_lock);
	spin_lock_irqsave(&g_zx201.rx_lock, flags);
	if (g_zx201.rx_reader == file) {
		WRITE_ONCE(g_zx201.rx_reader, NULL);
		/* Drop stale queued frames from the exiting reader so the next
		 * owner starts from a clean FIFO boundary.
		 */
		g_zx201.rx_head = 0;
		g_zx201.rx_tail = 0;
		g_zx201.rx_count = 0;
		was_owner = true;
	}
	spin_unlock_irqrestore(&g_zx201.rx_lock, flags);
	if (was_owner) {
		synchronize_net();
		if (g_zx201.needs_park) {
			int ret = zx279201_park();

			if (ret)
				pr_err("zx279201: failed to park owner hardware: %d\n", ret);
			else
				g_zx201.needs_park = false;
		}
		{
			int ret = zx279132_eth_miniolt_offload_flush(
				&g_zx201, ZX279132_MINIOLT_FLUSH_ALL);

			if (ret && ret != -ENODEV) {
				pr_err("zx279201: failed to flush owner offload flows: %d\n",
				       ret);
				g_zx201.needs_flush = true;
			} else {
				g_zx201.needs_flush = false;
			}
		}
		wake_up_interruptible_all(&g_zx201.rx_wq);
	}
	mutex_unlock(&g_zx201.owner_lock);
	return 0;
}

static const struct file_operations zx279201_fops = {
	.owner = THIS_MODULE,
	.poll = zx279201_poll,
	.release = zx279201_release,
	.unlocked_ioctl = zx279201_ioctl,
	.compat_ioctl = compat_ptr_ioctl,
};

static struct miscdevice zx279201_miscdev = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = ZX279201_DEVICE_NAME,
	.fops = &zx279201_fops,
	.mode = 0600,
};

static void zx279201_free_buffers(void)
{
	kfree(g_zx201.tx_ioctl_buf);
	g_zx201.tx_ioctl_buf = NULL;
	kfree(g_zx201.rx_ioctl_buf);
	g_zx201.rx_ioctl_buf = NULL;
	g_zx201.rx_ioctl_dirty_len = 0;
	kvfree(g_zx201.rx_ring);
	g_zx201.rx_ring = NULL;
}

static int __init zx279201_init(void)
{
	struct net_device *ndev;
	int cpu, ret;

	for_each_possible_cpu(cpu) {
		struct zx279201_pcpu_stats *pcpu =
			per_cpu_ptr(&zx279201_pcpu_stats, cpu);

		u64_stats_init(&pcpu->syncp);
	}

	spin_lock_init(&g_zx201.rx_lock);
	init_waitqueue_head(&g_zx201.rx_wq);
	mutex_init(&g_zx201.tx_ioctl_lock);
	mutex_init(&g_zx201.rx_ioctl_lock);
	mutex_init(&g_zx201.owner_lock);
	g_zx201.rx_ring = kvcalloc(ZX279201_RX_RING_SIZE,
				   sizeof(*g_zx201.rx_ring), GFP_KERNEL);
	g_zx201.tx_ioctl_buf = kzalloc(sizeof(*g_zx201.tx_ioctl_buf), GFP_KERNEL);
	g_zx201.rx_ioctl_buf = kzalloc(sizeof(*g_zx201.rx_ioctl_buf), GFP_KERNEL);
	if (!g_zx201.rx_ring || !g_zx201.tx_ioctl_buf || !g_zx201.rx_ioctl_buf) {
		zx279201_free_buffers();
		return -ENOMEM;
	}

	ndev = alloc_etherdev(0);
	if (!ndev) {
		zx279201_free_buffers();
		return -ENOMEM;
	}

	strscpy(ndev->name, ZX279201_NETDEV_NAME, IFNAMSIZ);
	eth_hw_addr_random(ndev);
	ndev->netdev_ops = &zx279201_netdev_ops;
	ndev->needed_headroom = VLAN_HLEN;
	ndev->pcpu_stat_type = NETDEV_PCPU_STAT_TSTATS;
	ndev->mtu = 1508;
	ndev->min_mtu = ETH_ZLEN;
	ndev->max_mtu = ZX279201_MAX_FRAME_LEN - ETH_HLEN - VLAN_HLEN;
	ndev->features |= NETIF_F_HW_VLAN_CTAG_RX | NETIF_F_HW_VLAN_CTAG_TX;
	ndev->hw_features |= NETIF_F_HW_VLAN_CTAG_RX | NETIF_F_HW_VLAN_CTAG_TX;

	ret = zx279132_eth_miniolt_register(&zx279201_miniolt_ops, &g_zx201);
	if (ret)
		pr_warn("zte-zx279201: mini-OLT hook unavailable (%d)\n", ret);

	ret = register_netdev(ndev);
	if (ret) {
		pr_err("zte-zx279201: failed to register %s (%d)\n",
		       ZX279201_NETDEV_NAME, ret);
		zx279132_eth_miniolt_unregister(&g_zx201);
		free_netdev(ndev);
		zx279201_free_buffers();
		return ret;
	}
	netif_carrier_off(ndev);
	WRITE_ONCE(g_zx201.ndev, ndev);

	ret = misc_register(&zx279201_miscdev);
	if (ret) {
		WRITE_ONCE(g_zx201.ndev, NULL);
		zx279132_eth_miniolt_unregister(&g_zx201);
		unregister_netdev(ndev);
		wake_up_interruptible_all(&g_zx201.rx_wq);
		free_netdev(ndev);
		zx279201_free_buffers();
		return ret;
	}

	pr_info("zte-zx279201: registered /dev/%s and %s (chip201=%d datapath=%d)\n",
		ZX279201_DEVICE_NAME, ndev->name,
		zx279132_eth_chip201_present(),
		zx279132_eth_miniolt_bound(&g_zx201));
	return 0;
}

static void __exit zx279201_exit(void)
{
	struct net_device *ndev = g_zx201.ndev;

	misc_deregister(&zx279201_miscdev);
	WRITE_ONCE(g_zx201.ndev, NULL);
	/*
	 * Unregister hook and drain eth->napi GRO state before tearing down
	 * fttr0 so no stale skb->dev reference outlives free_netdev().
	 */
	zx279132_eth_miniolt_unregister(&g_zx201);
	if (ndev)
		unregister_netdev(ndev);
	wake_up_interruptible_all(&g_zx201.rx_wq);
	if (ndev)
		free_netdev(ndev);
	mutex_lock(&g_zx201.tx_ioctl_lock);
	mutex_lock(&g_zx201.rx_ioctl_lock);
	zx279201_free_buffers();
	mutex_unlock(&g_zx201.rx_ioctl_lock);
	mutex_unlock(&g_zx201.tx_ioctl_lock);
	pr_info("zte-zx279201: unregistered /dev/%s and %s\n",
		ZX279201_DEVICE_NAME, ZX279201_NETDEV_NAME);
}

module_init(zx279201_init);
module_exit(zx279201_exit);

MODULE_LICENSE("GPL");
MODULE_AUTHOR("openwrt-fttr contributors");
MODULE_DESCRIPTION("ZTE ZX279201 mini-OLT companion transport and fttr0 netdev");
