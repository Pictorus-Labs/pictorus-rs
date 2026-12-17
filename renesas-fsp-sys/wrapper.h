/*
 * Bindgen entry point: the FSP interface headers this crate binds.
 *
 * Deliberately a subset. Binding all 115 headers under `ra/fsp/inc/api/` is not
 * possible -- several of them include FreeRTOS, ThreadX, LittleFS or FreeRTOS+FAT
 * headers that ship in other packs -- and is not wanted, because every added
 * header widens the surface that a pack upgrade can shift underneath us.
 *
 * Adding a peripheral means adding its `r_*_api.h` to the HEADERS list in
 * `script/vendor-headers.sh`, re-running that script, adding the include here,
 * and refreshing the bindings snapshot. See README.md.
 *
 * r_transfer_api.h is vendored but not included here: nothing drives the
 * transfer interface. r_adc_api.h and r_i2c_master_api.h include it, and
 * i2c_master_cfg_t holds transfer_instance_t pointers, so its types are bound.
 */

#include "r_adc_api.h"        /* ADC  */
#include "r_dac_api.h"        /* DAC  */
#include "r_i2c_master_api.h" /* I2C  */
#include "r_ioport_api.h"     /* GPIO */
#include "r_timer_api.h"      /* PWM  */
