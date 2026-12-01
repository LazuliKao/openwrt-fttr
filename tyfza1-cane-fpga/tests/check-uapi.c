/* SPDX-License-Identifier: GPL-2.0-only */
/* Cross-language/compat ABI contract: also asserted by the Rust transport tests. */
#include <stddef.h>
#include "../src/cane-fpga-uapi.h"

_Static_assert(sizeof(struct cane_fpga_reg) == 8, "reg struct size");
_Static_assert(offsetof(struct cane_fpga_reg, addr) == 0, "reg addr offset");
_Static_assert(offsetof(struct cane_fpga_reg, val) == 4, "reg val offset");
_Static_assert(CANE_FPGA_IOC_READ == 0xc0084601U, "read ioctl matches /dev/fpga_mdio");
_Static_assert(CANE_FPGA_IOC_WRITE == 0x40084602U, "write ioctl matches /dev/fpga_mdio");

_Static_assert(sizeof(struct cane_fpga_status) == 16, "status struct size");
_Static_assert(CANE_FPGA_IOC_GET_STATUS == 0x80104603U, "status ioctl");

_Static_assert(sizeof(struct cane_fpga_reset_pulse) == 16, "reset pulse struct size");
_Static_assert(CANE_FPGA_IOC_RESET_PULSE == 0x40104604U, "reset pulse ioctl");

_Static_assert(sizeof(struct cane_fpga_load_begin) == 16, "load begin struct size");
_Static_assert(CANE_FPGA_IOC_LOAD_BEGIN == 0xc0104605U, "load begin ioctl");

_Static_assert(sizeof(struct cane_fpga_load_end) == 16, "load end struct size");
_Static_assert(CANE_FPGA_IOC_LOAD_END == 0x80104606U, "load end ioctl");

_Static_assert(sizeof(struct cane_fpga_calibration) == 1040, "calibration struct size");
_Static_assert(offsetof(struct cane_fpga_calibration, data) == 16, "calibration data offset");
_Static_assert(CANE_FPGA_IOC_READ_CAL == 0x84104607U, "read calibration ioctl");

int main(void)
{
	return 0;
}
