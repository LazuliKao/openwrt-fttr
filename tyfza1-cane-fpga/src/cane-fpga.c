// SPDX-License-Identifier: GPL-2.0-only
/*
 * Thin MDIO Clause-22 register transport, GPIO control, NVMEM calibration
 * readback, and DW-SPI0 bitstream streaming for the Tianyi TYFZA1 Cane 2.5G
 * FTTR FPGA (/dev/fpga_mdio).
 *
 * All GPON/SerDes/optical/OMCI policy lives in openwrt-fttr userspace.
 */
#include <linux/clk.h>
#include <linux/compat.h>
#include <linux/delay.h>
#include <linux/fs.h>
#include <linux/gpio/consumer.h>
#include <linux/io.h>
#include <linux/kref.h>
#include <linux/ktime.h>
#include <linux/mdio.h>
#include <linux/miscdevice.h>
#include <linux/mm.h>
#include <linux/module.h>
#include <linux/mutex.h>
#include <linux/nvmem-consumer.h>
#include <linux/of.h>
#include <linux/of_mdio.h>
#include <linux/phy.h>
#include <linux/pinctrl/consumer.h>
#include <linux/platform_device.h>
#include <linux/sched.h>
#include <linux/slab.h>
#include <linux/uaccess.h>

#include "cane-fpga-uapi.h"

#define CANE_FPGA_DEFAULT_MDIO_ADDR	0x0f

static inline bool cane_version_valid(u32 version)
{
	return version != 0 && version != U32_MAX &&
	       version != 0x0000ffffU && version != 0xffff0000U;
}

/* Cane FPGA MDIO Clause-22 bridge registers on PHY address 0x0f. */
#define CANE_MDIO_ADDR_LO		0x10
#define CANE_MDIO_ADDR_HI		0x11
#define CANE_MDIO_WDATA_LO		0x12
#define CANE_MDIO_WDATA_HI		0x13
#define CANE_MDIO_RDATA_LO		0x14
#define CANE_MDIO_RDATA_HI		0x15
#define CANE_MDIO_READ_BIT		0x8000U

/* Cane FPGA indirect GPON MAC table ready/readback registers. */
#define CANE_REG_VERSION		0x00000000U
#define CANE_REG_MODE			0x00000011U
#define CANE_REG_IND_STATUS		0x00040040U
#define CANE_REG_IND_RDATA_404		0x00040072U
#define CANE_REG_IND_RDATA_408		0x00040073U
#define CANE_REG_IND_RDATA_410		0x00040074U
#define CANE_IND_READY_408		BIT(0)
#define CANE_IND_READY_404		BIT(1)
#define CANE_IND_READY_410		BIT(2)
#define CANE_IND_POLL_ATTEMPTS		20
#define CANE_IND_POLL_TIMEOUT_US	2000U
#define CANE_PANGO_SRAM_RETRIES		100
#define CANE_REG_FPGA_DEVICE		0x00000003U
#define CANE_GEN2_MIN_VERSION		0x24000000U
#define CANE_REG_ASIC_CHIP_ID		0x00c00044U
#define CANE_ASIC_CHIP_ID_UMM1001M	0x9690U

/* DesignWare APB SSI (DW-SPI0) register offsets for bitstream streaming. */
#define DW_SPI_CTRLR0			0x00
#define DW_SPI_SSIENR			0x08
#define DW_SPI_SER			0x10
#define DW_SPI_BAUDR			0x14
#define DW_SPI_SR			0x28
#define DW_SPI_DR			0x60

#define DW_SPI_CTRLR0_TX_8BIT		0x0107U	/* TMOD=TX_ONLY, DFS=8-bit */
#define DW_SPI_BAUDR_MIN		4U
#define DW_SPI_BAUDR_MAX		65534U
#define DW_SPI_SR_BUSY			BIT(0)
#define DW_SPI_SR_TFNF			BIT(1)
#define DW_SPI_SR_TFE			BIT(2)

/*
 * Default to 31.25 MHz (BAUDR=4 at 125 MHz APB, ~1 s bitstream load) while
 * matching stock Tianyi TYFZA1 sloader.ko (fw_load) handshake timeouts.
 * Configurable at runtime via /sys/module/tyfza1_cane_fpga/parameters/spi_max_hz
 * (e.g. 4000000 to match stock dtb1 spi-max-frequency for margin testing).
 */
#define CANE_SPI_DEFAULT_MAX_HZ		31250000U
#define CANE_SPI_MIN_HZ			100000U
#define CANE_SPI_MAX_HZ			31250000U
#define CANE_SPI_TRAILING_BYTES		64U
#define CANE_SPI_CHUNK_SIZE		16384U
#define CANE_SPI_MAX_BITSTREAM		(16U * 1024U * 1024U)
#define CANE_SPI_BYTE_TIMEOUT_US	10000U
#define CANE_SPI_DRAIN_TIMEOUT_US	50000U
#define CANE_INIT_B_LOW_TIMEOUT_MS	2000U
#define CANE_INIT_B_HIGH_TIMEOUT_MS	10000U
#define CANE_DONE_TIMEOUT_MS		10000U

static unsigned int spi_max_hz = CANE_SPI_DEFAULT_MAX_HZ;
module_param(spi_max_hz, uint, 0644);
MODULE_PARM_DESC(spi_max_hz,
		 "DW-SPI0 max FPGA bitstream clock in Hz (default 31250000, range 100000..31250000)");

struct cane_fpga {
	struct miscdevice misc;
	struct kref refs;
	struct mutex lock;
	struct device *dev;
	struct mii_bus *mdio_bus;
	u32 mdio_addr;
	void __iomem *spi_base;
	struct clk *apb_clk;
	struct pinctrl *pctl;
	struct pinctrl_state *spi_state;
	struct gpio_desc *enable_gpio;
	struct gpio_desc *init_b_gpio;
	struct gpio_desc *done_gpio;
	struct gpio_desc *prog_b_gpio;
	struct gpio_desc *cs_input_gpio;
	struct gpio_desc *rxd_input_gpio;
	struct file *load_owner;
	u32 load_bytes;
	u32 load_spi_hz;
	u32 load_baudr;
	u32 fpga_version;
	bool is_asic;
	bool present;
};

static void cane_fpga_free(struct kref *refs)
{
	struct cane_fpga *fpga = container_of(refs, struct cane_fpga, refs);

	mutex_destroy(&fpga->lock);
	kfree(fpga);
}

static bool cane_fpga_indirect_info(u32 addr, u32 *ready_bit, u32 *readback_reg)
{
	if (addr >= 0x40400U && addr <= 0x4047fU) {
		*ready_bit = CANE_IND_READY_404;
		*readback_reg = CANE_REG_IND_RDATA_404;
		return true;
	}
	if (addr >= 0x40800U && addr <= 0x408ffU) {
		*ready_bit = CANE_IND_READY_408;
		*readback_reg = CANE_REG_IND_RDATA_408;
		return true;
	}
	if (addr >= 0x41000U && addr <= 0x417ffU) {
		*ready_bit = CANE_IND_READY_410;
		*readback_reg = CANE_REG_IND_RDATA_410;
		return true;
	}
	return false;
}

static int cane_mdio_write_direct(struct cane_fpga *fpga, u32 addr, u32 val)
{
	int ret;

	ret = mdiobus_write(fpga->mdio_bus, fpga->mdio_addr, CANE_MDIO_ADDR_LO,
			    addr & 0xffffU);
	if (ret < 0)
		return ret;
	ret = mdiobus_write(fpga->mdio_bus, fpga->mdio_addr, CANE_MDIO_ADDR_HI,
			    (addr >> 16) & 0x7fffU);
	if (ret < 0)
		return ret;
	ret = mdiobus_write(fpga->mdio_bus, fpga->mdio_addr, CANE_MDIO_WDATA_LO,
			    val & 0xffffU);
	if (ret < 0)
		return ret;
	return mdiobus_write(fpga->mdio_bus, fpga->mdio_addr, CANE_MDIO_WDATA_HI,
			     (val >> 16) & 0xffffU);
}

static int cane_mdio_read_direct(struct cane_fpga *fpga, u32 addr, u32 *val)
{
	int ret, lo, hi;

	ret = mdiobus_write(fpga->mdio_bus, fpga->mdio_addr, CANE_MDIO_ADDR_LO,
			    addr & 0xffffU);
	if (ret < 0)
		return ret;
	ret = mdiobus_write(fpga->mdio_bus, fpga->mdio_addr, CANE_MDIO_ADDR_HI,
			    ((addr >> 16) & 0x7fffU) | CANE_MDIO_READ_BIT);
	if (ret < 0)
		return ret;
	lo = mdiobus_read(fpga->mdio_bus, fpga->mdio_addr, CANE_MDIO_RDATA_LO);
	if (lo < 0)
		return lo;
	hi = mdiobus_read(fpga->mdio_bus, fpga->mdio_addr, CANE_MDIO_RDATA_HI);
	if (hi < 0)
		return hi;

	*val = (((u32)hi & 0xffffU) << 16) | ((u32)lo & 0xffffU);
	return 0;
}

static int cane_poll_indirect_ready(struct cane_fpga *fpga, u32 ready_bit)
{
	ktime_t deadline = ktime_add_us(ktime_get(), CANE_IND_POLL_TIMEOUT_US);
	int i, ret;
	u32 status = 0;

	for (i = 0; i < CANE_IND_POLL_ATTEMPTS; i++) {
		ret = cane_mdio_read_direct(fpga, CANE_REG_IND_STATUS, &status);
		if (ret < 0)
			return ret;
		if (status & ready_bit)
			return 0;
		if (i > 0 && !ktime_before(ktime_get(), deadline))
			break;
		usleep_range(20, 40);
	}
	/* A stale word could make an empty ONU slot appear online or misreport DBA. */
	if (fpga->is_asic &&
	    (ready_bit == CANE_IND_READY_408 || ready_bit == CANE_IND_READY_410))
		return -ETIMEDOUT;
	dev_warn_once(fpga->dev,
		      "indirect GPON SRAM ready bit 0x%x did not assert (status=0x%08x); continuing with raw readback\n",
		      ready_bit, status);
	return 0;
}

static bool cane_detect_asic_locked(struct cane_fpga *fpga)
{
	u32 chip_id = 0;

	if (fpga->is_asic)
		return true;
	if (fpga->done_gpio && gpiod_get_value_cansleep(fpga->done_gpio) > 0 &&
	    cane_version_valid(fpga->fpga_version))
		return false;
	if (cane_mdio_read_direct(fpga, CANE_REG_ASIC_CHIP_ID, &chip_id) == 0 &&
	    (chip_id & 0xffffU) == CANE_ASIC_CHIP_ID_UMM1001M) {
		fpga->is_asic = true;
		return true;
	}
	return false;
}

static bool cane_is_gen1_direct_sram(struct cane_fpga *fpga)
{
	u32 ver = fpga->fpga_version;

	if (fpga->is_asic)
		return false;
	if (!cane_version_valid(ver)) {
		if (cane_mdio_read_direct(fpga, CANE_REG_VERSION, &ver) == 0 &&
		    cane_version_valid(ver))
			fpga->fpga_version = ver;
	}
	return cane_version_valid(fpga->fpga_version) &&
	       fpga->fpga_version < CANE_GEN2_MIN_VERSION;
}

static int cane_pango_sram_read_locked(struct cane_fpga *fpga, u32 addr,
				       u32 ready_bit, u32 *val)
{
	u32 status = 0;
	int i, ret;

	for (i = 0; i < CANE_PANGO_SRAM_RETRIES; i++) {
		ret = cane_mdio_read_direct(fpga, addr, val);
		if (ret < 0)
			return ret;
		ret = cane_mdio_read_direct(fpga, CANE_REG_IND_STATUS, &status);
		if (ret < 0)
			return ret;
		if (status & ready_bit)
			return 0;
	}
	dev_warn_once(fpga->dev,
		      "Pango GPON SRAM read 0x%05x ready bit 0x%x busy after %d retries (status=0x%08x)\n",
		      addr, ready_bit, CANE_PANGO_SRAM_RETRIES, status);
	return 0;
}

static int cane_pango_sram_write_locked(struct cane_fpga *fpga, u32 addr,
					u32 val, u32 ready_bit)
{
	u32 status = 0;
	int i, ret;

	for (i = 0; i < CANE_PANGO_SRAM_RETRIES; i++) {
		ret = cane_mdio_write_direct(fpga, addr, val);
		if (ret < 0)
			return ret;
		ret = cane_mdio_read_direct(fpga, CANE_REG_IND_STATUS, &status);
		if (ret < 0)
			return ret;
		if (status & ready_bit)
			return 0;
	}
	dev_warn_once(fpga->dev,
		      "Pango GPON SRAM write 0x%05x ready bit 0x%x busy after %d retries (status=0x%08x)\n",
		      addr, ready_bit, CANE_PANGO_SRAM_RETRIES, status);
	return 0;
}

static int cane_reg_read_locked(struct cane_fpga *fpga, u32 addr, u32 *val)
{
	u32 ready_bit, readback_reg, dummy;
	int ret;

	if (!cane_fpga_indirect_info(addr, &ready_bit, &readback_reg)) {
		ret = cane_mdio_read_direct(fpga, addr, val);
		if (ret == 0) {
			if (addr == CANE_REG_VERSION && cane_version_valid(*val))
				fpga->fpga_version = *val;
			else if (addr == CANE_REG_ASIC_CHIP_ID &&
				 (*val & 0xffffU) == CANE_ASIC_CHIP_ID_UMM1001M)
				fpga->is_asic = true;
		}
		return ret;
	}

	/* UMM1001M (0x24022300) returns zero on 0x408xx and 0x410xx trigger
	 * reads. Fetch the indirect readback word from 0x40073 / 0x40074
	 * after ACK under the same lock. Leave 0x404xx unchanged.
	 */
	if (cane_detect_asic_locked(fpga) &&
	    ready_bit != CANE_IND_READY_408 &&
	    ready_bit != CANE_IND_READY_410)
		return cane_pango_sram_read_locked(fpga, addr, ready_bit, val);

	if (cane_is_gen1_direct_sram(fpga)) {
		if (ready_bit == CANE_IND_READY_410)
			return cane_mdio_read_direct(fpga, addr, val);
		return cane_pango_sram_read_locked(fpga, addr, ready_bit, val);
	}

	ret = cane_mdio_read_direct(fpga, addr, &dummy);
	if (ret < 0)
		return ret;
	ret = cane_poll_indirect_ready(fpga, ready_bit);
	if (ret < 0)
		return ret;
	return cane_mdio_read_direct(fpga, readback_reg, val);
}

static int cane_reg_write_locked(struct cane_fpga *fpga, u32 addr, u32 val)
{
	u32 ready_bit, readback_reg;
	int ret;

	if (!cane_fpga_indirect_info(addr, &ready_bit, &readback_reg))
		return cane_mdio_write_direct(fpga, addr, val);

	if (cane_detect_asic_locked(fpga))
		return cane_pango_sram_write_locked(fpga, addr, val, ready_bit);

	if (cane_is_gen1_direct_sram(fpga)) {
		if (ready_bit == CANE_IND_READY_410)
			return cane_mdio_write_direct(fpga, addr, val);
		return cane_pango_sram_write_locked(fpga, addr, val, ready_bit);
	}

	ret = cane_mdio_write_direct(fpga, addr, val);
	if (ret < 0)
		return ret;
	return cane_poll_indirect_ready(fpga, ready_bit);
}

static int cane_spi_wait_tfnf(struct cane_fpga *fpga)
{
	ktime_t deadline;

	if (likely(readl(fpga->spi_base + DW_SPI_SR) & DW_SPI_SR_TFNF))
		return 0;

	deadline = ktime_add_us(ktime_get(), CANE_SPI_BYTE_TIMEOUT_US);
	while (!(readl(fpga->spi_base + DW_SPI_SR) & DW_SPI_SR_TFNF)) {
		if (!ktime_before(ktime_get(), deadline))
			return -ETIMEDOUT;
		cpu_relax();
	}
	return 0;
}

static bool cane_wait_gpio_level(struct gpio_desc *gpio, int target,
				 unsigned int timeout_ms, u32 *elapsed_ms)
{
	ktime_t start = ktime_get();
	ktime_t deadline = ktime_add_ms(start, timeout_ms);
	int val;

	for (;;) {
		val = gpiod_get_value_cansleep(gpio);
		if (val >= 0 && ((val > 0) == (target != 0))) {
			if (elapsed_ms)
				*elapsed_ms = (u32)ktime_ms_delta(ktime_get(), start);
			return true;
		}
		if (!ktime_before(ktime_get(), deadline)) {
			if (elapsed_ms)
				*elapsed_ms = (u32)ktime_ms_delta(ktime_get(), start);
			return false;
		}
		usleep_range(1000, 2000);
	}
}

static u32 cane_spi_compute_baudr(unsigned long apb_rate, u32 *actual_hz)
{
	unsigned long target_hz = clamp_t(unsigned long, spi_max_hz,
					  CANE_SPI_MIN_HZ, CANE_SPI_MAX_HZ);
	unsigned long rate = apb_rate ? apb_rate : 125000000UL;
	unsigned long div;

	div = DIV_ROUND_UP(rate, target_hz);
	if (div < DW_SPI_BAUDR_MIN)
		div = DW_SPI_BAUDR_MIN;
	if (div & 1UL)
		div++;
	if (div > DW_SPI_BAUDR_MAX)
		div = DW_SPI_BAUDR_MAX;
	if (actual_hz)
		*actual_hz = (u32)(rate / div);
	return (u32)div;
}

static int cane_spi_wait_drain(struct cane_fpga *fpga)
{
	ktime_t deadline = ktime_add_us(ktime_get(), CANE_SPI_DRAIN_TIMEOUT_US);
	u32 sr;

	for (;;) {
		sr = readl(fpga->spi_base + DW_SPI_SR);
		if ((sr & DW_SPI_SR_TFE) && !(sr & DW_SPI_SR_BUSY))
			return 0;
		if (!ktime_before(ktime_get(), deadline))
			return -ETIMEDOUT;
		usleep_range(50, 100);
	}
}

static void cane_spi_abort_locked(struct cane_fpga *fpga)
{
	if (fpga->spi_base)
		writel(0, fpga->spi_base + DW_SPI_SSIENR);
	fpga->load_owner = NULL;
	fpga->load_bytes = 0;
}

static u32 cane_status_flags_locked(struct cane_fpga *fpga)
{
	u32 flags = 0;

	if (fpga->init_b_gpio && gpiod_get_value_cansleep(fpga->init_b_gpio) > 0)
		flags |= CANE_FPGA_STATUS_INIT_B;
	if (fpga->done_gpio && gpiod_get_value_cansleep(fpga->done_gpio) > 0)
		flags |= CANE_FPGA_STATUS_DONE;
	if (fpga->spi_base)
		flags |= CANE_FPGA_STATUS_HAS_SPI;
	if (of_property_present(fpga->dev->of_node, "nvmem-cells"))
		flags |= CANE_FPGA_STATUS_HAS_CAL_NVMEM;
	if (fpga->load_owner)
		flags |= CANE_FPGA_STATUS_LOADING;
	if (fpga->is_asic)
		flags |= CANE_FPGA_STATUS_ASIC;
	return flags;
}

static int cane_ioctl_get_status_locked(struct cane_fpga *fpga,
					struct cane_fpga_status *st)
{
	u32 version = 0;

	memset(st, 0, sizeof(*st));
	if (!fpga->load_owner) {
		cane_detect_asic_locked(fpga);
		if (cane_reg_read_locked(fpga, CANE_REG_VERSION, &version) == 0)
			st->fpga_version = version;
		if (fpga->is_asic && !cane_version_valid(st->fpga_version))
			st->fpga_version = CANE_ASIC_CHIP_ID_UMM1001M;
	}
	st->flags = cane_status_flags_locked(fpga);
	return 0;
}

static int cane_ioctl_reset_pulse_locked(struct cane_fpga *fpga,
					 const struct cane_fpga_reset_pulse *req)
{
	if (req->reserved[0] || req->reserved[1])
		return -EINVAL;
	if (req->low_ms < 1 || req->low_ms > 1000 || req->settle_ms > 2000)
		return -EINVAL;
	if (!fpga->prog_b_gpio)
		return -EOPNOTSUPP;
	if (fpga->load_owner)
		return -EBUSY;

	gpiod_direction_output(fpga->prog_b_gpio, 0);
	msleep(req->low_ms);
	gpiod_direction_output(fpga->prog_b_gpio, 1);
	if (req->settle_ms)
		msleep(req->settle_ms);
	fpga->fpga_version = 0;
	return 0;
}

static int cane_ioctl_load_begin_locked(struct cane_fpga *fpga,
					struct file *file,
					struct cane_fpga_load_begin *req)
{
	u32 version = 0;
	u32 baudr, spi_hz = 0;
	u32 init_low_ms = 0, init_high_ms = 0;
	unsigned long apb_rate;
	int init_before, done_before;
	int ret;

	if (req->reserved || (req->flags & ~CANE_FPGA_LOAD_FORCE))
		return -EINVAL;
	if (fpga->load_owner)
		return -EBUSY;

	req->already_loaded = 0;
	req->fpga_version = 0;

	if (cane_detect_asic_locked(fpga)) {
		if (req->flags & CANE_FPGA_LOAD_FORCE)
			return -EOPNOTSUPP;
		req->already_loaded = 1;
		if (cane_reg_read_locked(fpga, CANE_REG_VERSION, &version) == 0 &&
		    cane_version_valid(version))
			req->fpga_version = version;
		else
			req->fpga_version = CANE_ASIC_CHIP_ID_UMM1001M;
		return 0;
	}

	if (!fpga->spi_base || !fpga->enable_gpio || !fpga->init_b_gpio ||
	    !fpga->done_gpio || !fpga->prog_b_gpio)
		return -EOPNOTSUPP;

	if (!(req->flags & CANE_FPGA_LOAD_FORCE) &&
	    gpiod_get_value_cansleep(fpga->done_gpio) > 0 &&
	    cane_reg_read_locked(fpga, CANE_REG_VERSION, &version) == 0 &&
	    cane_version_valid(version)) {
		req->already_loaded = 1;
		req->fpga_version = version;
		return 0;
	}

	if (fpga->pctl && fpga->spi_state) {
		ret = pinctrl_select_state(fpga->pctl, fpga->spi_state);
		if (ret) {
			dev_err(fpga->dev, "failed to select spi pinctrl state: %d\n", ret);
			return ret;
		}
	}

	/*
	 * Match stock sloader.ko: keep SPI0_CS (GPIO_013) and SPI0_RXD
	 * (GPIO_014) in high-Z GPIO input mode so DW-SPI0 TX FIFO boundaries
	 * never toggle CS mid-bitstream on 2-wire Pango Slave Serial.
	 */
	if (fpga->cs_input_gpio)
		gpiod_direction_input(fpga->cs_input_gpio);
	if (fpga->rxd_input_gpio)
		gpiod_direction_input(fpga->rxd_input_gpio);

	gpiod_direction_output(fpga->enable_gpio, 1);
	msleep(50);

	init_before = gpiod_get_value_cansleep(fpga->init_b_gpio);
	gpiod_direction_output(fpga->prog_b_gpio, 1);
	usleep_range(2000, 3000);
	gpiod_direction_output(fpga->prog_b_gpio, 0);

	if (!cane_wait_gpio_level(fpga->init_b_gpio, 0,
				  CANE_INIT_B_LOW_TIMEOUT_MS, &init_low_ms)) {
		gpiod_direction_output(fpga->prog_b_gpio, 1);
		dev_err(fpga->dev,
			"FPGA INIT_B did not go low after PROG_B=0 within %u ms (before=%d, now=%d, done=%d)\n",
			CANE_INIT_B_LOW_TIMEOUT_MS, init_before,
			gpiod_get_value_cansleep(fpga->init_b_gpio),
			gpiod_get_value_cansleep(fpga->done_gpio));
		return -ETIMEDOUT;
	}

	usleep_range(2000, 3000);
	gpiod_direction_output(fpga->prog_b_gpio, 1);

	if (!cane_wait_gpio_level(fpga->init_b_gpio, 1,
				  CANE_INIT_B_HIGH_TIMEOUT_MS, &init_high_ms)) {
		dev_err(fpga->dev,
			"FPGA INIT_B did not assert within %u ms (before=%d, low=%u ms, now=%d, done=%d)\n",
			CANE_INIT_B_HIGH_TIMEOUT_MS, init_before, init_low_ms,
			gpiod_get_value_cansleep(fpga->init_b_gpio),
			gpiod_get_value_cansleep(fpga->done_gpio));
		return -ETIMEDOUT;
	}

	done_before = gpiod_get_value_cansleep(fpga->done_gpio);
	apb_rate = fpga->apb_clk ? clk_get_rate(fpga->apb_clk) : 0;
	baudr = cane_spi_compute_baudr(apb_rate, &spi_hz);

	dev_info(fpga->dev,
		 "starting FPGA bitstream load (spi=%u Hz, baudr=%u, init_b low=%u ms high=%u ms, done_before=%d)\n",
		 spi_hz, baudr, init_low_ms, init_high_ms, done_before);

	writel(0, fpga->spi_base + DW_SPI_SSIENR);
	writel(DW_SPI_CTRLR0_TX_8BIT, fpga->spi_base + DW_SPI_CTRLR0);
	writel(baudr, fpga->spi_base + DW_SPI_BAUDR);
	writel(0x1U, fpga->spi_base + DW_SPI_SER);
	writel(1, fpga->spi_base + DW_SPI_SSIENR);

	fpga->load_owner = file;
	fpga->load_bytes = 0;
	fpga->load_spi_hz = spi_hz;
	fpga->load_baudr = baudr;
	fpga->fpga_version = 0;
	return 0;
}

static int cane_ioctl_load_end_locked(struct cane_fpga *fpga,
				      struct file *file,
				      struct cane_fpga_load_end *rsp)
{
	u32 version = 0, mode = 0, done_ms = 0;
	unsigned int i;
	int ret;

	if (fpga->load_owner != file)
		return -EINVAL;

	memset(rsp, 0, sizeof(*rsp));
	rsp->bytes_loaded = fpga->load_bytes;

	for (i = 0; i < CANE_SPI_TRAILING_BYTES; i++) {
		ret = cane_spi_wait_tfnf(fpga);
		if (ret) {
			cane_spi_abort_locked(fpga);
			return ret;
		}
		writel(0xffU, fpga->spi_base + DW_SPI_DR);
	}

	ret = cane_spi_wait_drain(fpga);
	cane_spi_abort_locked(fpga);
	if (ret)
		return ret;

	if (!cane_wait_gpio_level(fpga->done_gpio, 1,
				  CANE_DONE_TIMEOUT_MS, &done_ms)) {
		rsp->flags = cane_status_flags_locked(fpga);
		dev_err(fpga->dev,
			"FPGA DONE did not assert after %u bytes within %u ms (init_b=%d, done=%d, spi=%u Hz, baudr=%u)\n",
			rsp->bytes_loaded, CANE_DONE_TIMEOUT_MS,
			gpiod_get_value_cansleep(fpga->init_b_gpio),
			gpiod_get_value_cansleep(fpga->done_gpio),
			fpga->load_spi_hz, fpga->load_baudr);
		return -EIO;
	}

	rsp->flags = cane_status_flags_locked(fpga);
	dev_info(fpga->dev,
		 "FPGA bitstream loaded %u bytes (done=%u ms, init_b=%d, spi=%u Hz)\n",
		 rsp->bytes_loaded, done_ms,
		 gpiod_get_value_cansleep(fpga->init_b_gpio),
		 fpga->load_spi_hz);

	msleep(20);
	ret = cane_reg_read_locked(fpga, CANE_REG_VERSION, &version);
	if (ret < 0)
		return ret;
	rsp->fpga_version = version;

	if (cane_version_valid(version) &&
	    cane_reg_read_locked(fpga, CANE_REG_MODE, &mode) == 0 &&
	    mode != 0)
		cane_reg_write_locked(fpga, CANE_REG_MODE, 0);

	return 0;
}

static int cane_ioctl_read_cal_locked(struct cane_fpga *fpga,
				      struct cane_fpga_calibration *cal)
{
	struct nvmem_cell *cell;
	void *buf;
	size_t len = 0;

	memset(cal, 0, sizeof(*cal));
	cell = nvmem_cell_get(fpga->dev, "calibration");
	if (IS_ERR(cell))
		return PTR_ERR(cell);

	buf = nvmem_cell_read(cell, &len);
	nvmem_cell_put(cell);
	if (IS_ERR(buf))
		return PTR_ERR(buf);

	if (len == 0 || len > CANE_FPGA_CAL_MAX_BYTES) {
		kfree(buf);
		return -EMSGSIZE;
	}

	memcpy(cal->data, buf, len);
	cal->length = (u32)len;
	kfree(buf);
	return 0;
}

static int cane_fpga_open(struct inode *inode, struct file *file)
{
	struct cane_fpga *fpga = container_of(file->private_data,
					      struct cane_fpga, misc);
	int ret = 0;

	mutex_lock(&fpga->lock);
	if (!fpga->present) {
		ret = -ENODEV;
	} else {
		kref_get(&fpga->refs);
		file->private_data = fpga;
		nonseekable_open(inode, file);
	}
	mutex_unlock(&fpga->lock);
	return ret;
}

static int cane_fpga_release(struct inode *inode, struct file *file)
{
	struct cane_fpga *fpga = file->private_data;

	mutex_lock(&fpga->lock);
	if (fpga->load_owner == file)
		cane_spi_abort_locked(fpga);
	mutex_unlock(&fpga->lock);
	kref_put(&fpga->refs, cane_fpga_free);
	return 0;
}

static ssize_t cane_fpga_write(struct file *file, const char __user *ubuf,
			       size_t count, loff_t *ppos)
{
	struct cane_fpga *fpga = file->private_data;
	u8 *chunk;
	size_t written = 0;
	int ret = 0;

	if (count == 0)
		return 0;

	chunk = kvmalloc(min_t(size_t, count, CANE_SPI_CHUNK_SIZE), GFP_KERNEL);
	if (!chunk)
		return -ENOMEM;

	mutex_lock(&fpga->lock);
	if (!fpga->present) {
		ret = -ENODEV;
		goto out_unlock;
	}
	if (fpga->load_owner != file) {
		ret = -EINVAL;
		goto out_unlock;
	}
	if (count > CANE_SPI_MAX_BITSTREAM - fpga->load_bytes) {
		cane_spi_abort_locked(fpga);
		ret = -EFBIG;
		goto out_unlock;
	}

	while (written < count) {
		size_t step = min_t(size_t, count - written, CANE_SPI_CHUNK_SIZE);
		size_t i;

		if (copy_from_user(chunk, ubuf + written, step)) {
			cane_spi_abort_locked(fpga);
			ret = -EFAULT;
			goto out_unlock;
		}
		for (i = 0; i < step; i++) {
			ret = cane_spi_wait_tfnf(fpga);
			if (ret) {
				cane_spi_abort_locked(fpga);
				goto out_unlock;
			}
			writel(chunk[i], fpga->spi_base + DW_SPI_DR);
		}
		written += step;
		fpga->load_bytes += (u32)step;
		cond_resched();
	}

out_unlock:
	mutex_unlock(&fpga->lock);
	kvfree(chunk);
	return ret ? ret : (ssize_t)written;
}

static long cane_fpga_ioctl(struct file *file, unsigned int cmd,
			    unsigned long arg)
{
	struct cane_fpga *fpga = file->private_data;
	void __user *uarg = (void __user *)arg;
	int ret;

	mutex_lock(&fpga->lock);
	if (!fpga->present) {
		ret = -ENODEV;
		goto out_unlock;
	}

	switch (cmd) {
	case CANE_FPGA_IOC_READ: {
		struct cane_fpga_reg reg;

		if (fpga->load_owner) {
			ret = -EBUSY;
			break;
		}
		if (copy_from_user(&reg, uarg, sizeof(reg))) {
			ret = -EFAULT;
			break;
		}
		ret = cane_reg_read_locked(fpga, reg.addr, &reg.val);
		if (!ret && copy_to_user(uarg, &reg, sizeof(reg)))
			ret = -EFAULT;
		break;
	}
	case CANE_FPGA_IOC_WRITE: {
		struct cane_fpga_reg reg;

		if (fpga->load_owner) {
			ret = -EBUSY;
			break;
		}
		if (copy_from_user(&reg, uarg, sizeof(reg))) {
			ret = -EFAULT;
			break;
		}
		ret = cane_reg_write_locked(fpga, reg.addr, reg.val);
		break;
	}
	case CANE_FPGA_IOC_GET_STATUS: {
		struct cane_fpga_status st;

		ret = cane_ioctl_get_status_locked(fpga, &st);
		if (!ret && copy_to_user(uarg, &st, sizeof(st)))
			ret = -EFAULT;
		break;
	}
	case CANE_FPGA_IOC_RESET_PULSE: {
		struct cane_fpga_reset_pulse req;

		if (copy_from_user(&req, uarg, sizeof(req))) {
			ret = -EFAULT;
			break;
		}
		ret = cane_ioctl_reset_pulse_locked(fpga, &req);
		break;
	}
	case CANE_FPGA_IOC_LOAD_BEGIN: {
		struct cane_fpga_load_begin req;

		if (copy_from_user(&req, uarg, sizeof(req))) {
			ret = -EFAULT;
			break;
		}
		ret = cane_ioctl_load_begin_locked(fpga, file, &req);
		if (!ret && copy_to_user(uarg, &req, sizeof(req))) {
			if (fpga->load_owner == file)
				cane_spi_abort_locked(fpga);
			ret = -EFAULT;
		}
		break;
	}
	case CANE_FPGA_IOC_LOAD_END: {
		struct cane_fpga_load_end rsp;

		ret = cane_ioctl_load_end_locked(fpga, file, &rsp);
		if (!ret && copy_to_user(uarg, &rsp, sizeof(rsp)))
			ret = -EFAULT;
		break;
	}
	case CANE_FPGA_IOC_READ_CAL: {
		struct cane_fpga_calibration *cal;

		cal = kmalloc(sizeof(*cal), GFP_KERNEL);
		if (!cal) {
			ret = -ENOMEM;
			break;
		}
		ret = cane_ioctl_read_cal_locked(fpga, cal);
		if (!ret && copy_to_user(uarg, cal, sizeof(*cal)))
			ret = -EFAULT;
		kfree(cal);
		break;
	}
	default:
		ret = -ENOTTY;
		break;
	}

out_unlock:
	mutex_unlock(&fpga->lock);
	return ret;
}

static const struct file_operations cane_fpga_fops = {
	.owner		= THIS_MODULE,
	.open		= cane_fpga_open,
	.release	= cane_fpga_release,
	.write		= cane_fpga_write,
	.unlocked_ioctl	= cane_fpga_ioctl,
	.compat_ioctl	= compat_ptr_ioctl,
};

static void cane_clk_disable_unprepare(void *data)
{
	clk_disable_unprepare(data);
}

static int cane_fpga_probe(struct platform_device *pdev)
{
	struct device *dev = &pdev->dev;
	struct device_node *mdio_np;
	struct resource *res;
	struct cane_fpga *fpga;
	int ret;

	mdio_np = of_parse_phandle(dev->of_node, "mdio-bus", 0);
	if (!mdio_np) {
		dev_err(dev, "missing mdio-bus phandle\n");
		return -EINVAL;
	}

	fpga = kzalloc(sizeof(*fpga), GFP_KERNEL);
	if (!fpga) {
		of_node_put(mdio_np);
		return -ENOMEM;
	}

	kref_init(&fpga->refs);
	mutex_init(&fpga->lock);
	fpga->dev = dev;
	fpga->mdio_addr = CANE_FPGA_DEFAULT_MDIO_ADDR;
	of_property_read_u32(dev->of_node, "mdio-addr", &fpga->mdio_addr);
	if (fpga->mdio_addr >= PHY_MAX_ADDR) {
		of_node_put(mdio_np);
		kref_put(&fpga->refs, cane_fpga_free);
		return -EINVAL;
	}

	fpga->mdio_bus = of_mdio_find_bus(mdio_np);
	of_node_put(mdio_np);
	if (!fpga->mdio_bus) {
		kref_put(&fpga->refs, cane_fpga_free);
		return -EPROBE_DEFER;
	}

	res = platform_get_resource_byname(pdev, IORESOURCE_MEM, "spi");
	if (res) {
		fpga->spi_base = devm_ioremap_resource(dev, res);
		if (IS_ERR(fpga->spi_base)) {
			ret = PTR_ERR(fpga->spi_base);
			goto err_put_bus;
		}
	}

	fpga->apb_clk = devm_clk_get_optional(dev, NULL);
	if (IS_ERR(fpga->apb_clk)) {
		ret = PTR_ERR(fpga->apb_clk);
		goto err_put_bus;
	}
	if (fpga->apb_clk) {
		ret = clk_prepare_enable(fpga->apb_clk);
		if (ret)
			goto err_put_bus;
		ret = devm_add_action_or_reset(dev, cane_clk_disable_unprepare,
					       fpga->apb_clk);
		if (ret)
			goto err_put_bus;
	}

	fpga->pctl = devm_pinctrl_get(dev);
	if (IS_ERR(fpga->pctl)) {
		fpga->pctl = NULL;
	} else {
		fpga->spi_state = pinctrl_lookup_state(fpga->pctl, "spi");
		if (IS_ERR(fpga->spi_state))
			fpga->spi_state = NULL;
	}

	fpga->enable_gpio = devm_gpiod_get_optional(dev, "enable", GPIOD_ASIS);
	if (IS_ERR(fpga->enable_gpio)) {
		ret = PTR_ERR(fpga->enable_gpio);
		goto err_put_bus;
	}
	fpga->init_b_gpio = devm_gpiod_get_optional(dev, "init-b", GPIOD_IN);
	if (IS_ERR(fpga->init_b_gpio)) {
		ret = PTR_ERR(fpga->init_b_gpio);
		goto err_put_bus;
	}
	fpga->done_gpio = devm_gpiod_get_optional(dev, "done", GPIOD_IN);
	if (IS_ERR(fpga->done_gpio)) {
		ret = PTR_ERR(fpga->done_gpio);
		goto err_put_bus;
	}
	fpga->prog_b_gpio = devm_gpiod_get_optional(dev, "prog-b", GPIOD_ASIS);
	if (IS_ERR(fpga->prog_b_gpio)) {
		ret = PTR_ERR(fpga->prog_b_gpio);
		goto err_put_bus;
	}
	fpga->cs_input_gpio = devm_gpiod_get_optional(dev, "cs-as-input", GPIOD_IN);
	if (IS_ERR(fpga->cs_input_gpio)) {
		ret = PTR_ERR(fpga->cs_input_gpio);
		goto err_put_bus;
	}
	fpga->rxd_input_gpio = devm_gpiod_get_optional(dev, "rxd-as-input", GPIOD_IN);
	if (IS_ERR(fpga->rxd_input_gpio)) {
		ret = PTR_ERR(fpga->rxd_input_gpio);
		goto err_put_bus;
	}

	fpga->misc.minor = MISC_DYNAMIC_MINOR;
	fpga->misc.name = "fpga_mdio";
	fpga->misc.fops = &cane_fpga_fops;
	fpga->misc.parent = dev;
	fpga->present = true;

	ret = misc_register(&fpga->misc);
	if (ret)
		goto err_put_bus;

	mutex_lock(&fpga->lock);
	cane_detect_asic_locked(fpga);
	mutex_unlock(&fpga->lock);

	platform_set_drvdata(pdev, fpga);
	dev_info(dev, "registered /dev/%s (mdio phy 0x%02x, %s, spi %s)\n",
		 fpga->misc.name, fpga->mdio_addr,
		 fpga->is_asic ? "UMM1001M ASIC" : "FPGA",
		 fpga->spi_base ? "enabled" : "absent");
	return 0;

err_put_bus:
	put_device(&fpga->mdio_bus->dev);
	kref_put(&fpga->refs, cane_fpga_free);
	return ret;
}

static void cane_fpga_remove(struct platform_device *pdev)
{
	struct cane_fpga *fpga = platform_get_drvdata(pdev);

	mutex_lock(&fpga->lock);
	cane_spi_abort_locked(fpga);
	fpga->present = false;
	mutex_unlock(&fpga->lock);

	misc_deregister(&fpga->misc);
	put_device(&fpga->mdio_bus->dev);
	kref_put(&fpga->refs, cane_fpga_free);
}

static const struct of_device_id cane_fpga_of_match[] = {
	{ .compatible = "realtek,cane-fttr-fpga" },
	{ }
};
MODULE_DEVICE_TABLE(of, cane_fpga_of_match);

static struct platform_driver cane_fpga_driver = {
	.probe = cane_fpga_probe,
	.remove = cane_fpga_remove,
	.driver = {
		.name = "tyfza1-cane-fpga",
		.of_match_table = cane_fpga_of_match,
	},
};
module_platform_driver(cane_fpga_driver);

MODULE_DESCRIPTION("Tianyi TYFZA1 Cane 2.5G FTTR FPGA MDIO/SPI transport");
MODULE_LICENSE("GPL");
