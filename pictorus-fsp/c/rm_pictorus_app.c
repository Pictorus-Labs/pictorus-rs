/*
 * rm_pictorus_app.c -- the FSP-side half of the Pictorus seam.
 *
 * Shipped in the generated pack as source, so the user's e2 studio project
 * compiles it against its own BSP. 
 */

#include "rm_pictorus_app.h"

/* Generated from the module description's <config> element into
 * ra_cfg/fsp_cfg/. Supplies RM_PICTORUS_APP_CFG_HEAP_BYTES. */
#include "rm_pictorus_app_cfg.h"

/**********************************************************************************************************************
 * The heap
 *********************************************************************************************************************/

/*
 * Set BSP_CFG_HEAP_BYTES to 0 in the BSP properties. Otherwise FSP reserves a
 * `g_heap` for newlib's sbrk that nothing here uses, and the two arenas compete
 * for the same RAM.
 *
 * Aligned to 8 rather than left to the compiler: the Rust allocator hands out
 * blocks from this buffer for types whose alignment it knows and this file does
 * not, and 8 covers every alignment a Cortex-M scalar or pointer can ask for.
 * The module description constrains the property to at least 256 bytes, so the
 * array is never zero-length.
 */
uint8_t g_rm_pictorus_heap[RM_PICTORUS_APP_CFG_HEAP_BYTES] BSP_ALIGN_VARIABLE(8);

/**********************************************************************************************************************
 * Forward declarations
 *********************************************************************************************************************/

static fsp_err_t rm_pictorus_open(rm_pictorus_ctrl_t * const p_ctrl, rm_pictorus_cfg_t const * const p_cfg);
static fsp_err_t rm_pictorus_update(rm_pictorus_ctrl_t * const p_ctrl, double app_time_s);
static fsp_err_t rm_pictorus_run(rm_pictorus_ctrl_t * const p_ctrl);
static fsp_err_t rm_pictorus_close(rm_pictorus_ctrl_t * const p_ctrl);

void rm_pictorus_timer_callback(timer_callback_args_t * p_args);

/*
 * The module vtable, following the same four-type convention as every FSP
 * driver so that the module reads as native in the Stacks tab and in Developer
 * Assistance snippets.
 */
const rm_pictorus_api_t g_rm_pictorus_on_rm_pictorus =
{
    .open   = rm_pictorus_open,
    .update = rm_pictorus_update,
    .run    = rm_pictorus_run,
    .close  = rm_pictorus_close,
};

/**********************************************************************************************************************
 * Time
 *********************************************************************************************************************/

/*
 * Elapsed seconds since open(), from the general purpose timer timer.
 */
static double rm_pictorus_time_seconds (rm_pictorus_instance_ctrl_t * const p_ctrl)
{
    timer_instance_t const * p_timer = p_ctrl->p_cfg->p_bindings->p_time_base;
    timer_status_t           status  = {0};

    /* elapsed_periods is 64-bit and the core is 32-bit, so a plain read is two
     * loads and the callback can land between them. Use critical section to 
     * guard against an ISR occuring between reads. */
    FSP_CRITICAL_SECTION_DEFINE;

    uint64_t periods;
    FSP_CRITICAL_SECTION_ENTER;
    periods = p_ctrl->elapsed_periods;
    FSP_CRITICAL_SECTION_EXIT;

    for (uint32_t attempt = 0; attempt < 2U; attempt++)
    {
        if (FSP_SUCCESS != p_timer->p_api->statusGet(p_timer->p_ctrl, &status))
        {
            status.counter = 0U;
            break;
        }

        uint64_t recheck;
        FSP_CRITICAL_SECTION_ENTER;
        recheck = p_ctrl->elapsed_periods;
        FSP_CRITICAL_SECTION_EXIT;

        if (recheck == periods)
        {
            break;
        }
        periods = recheck;
    }

    uint32_t elapsed_in_period = status.counter;
    if (TIMER_DIRECTION_DOWN == p_ctrl->timer_direction)
    {
        elapsed_in_period = p_ctrl->timer_period_counts - status.counter;
    }

    uint64_t counts = (periods * (uint64_t) p_ctrl->timer_period_counts) + (uint64_t) elapsed_in_period;

    return (double) counts / (double) p_ctrl->timer_clock_hz;
}

/*
 * Time-base expiry. Runs in ISR context and does the least possible.
 */
void rm_pictorus_timer_callback (timer_callback_args_t * p_args)
{
    if ((NULL == p_args) || (NULL == p_args->p_context))
    {
        return;
    }

    rm_pictorus_instance_ctrl_t * p_ctrl = (rm_pictorus_instance_ctrl_t *) p_args->p_context;

    p_ctrl->elapsed_periods++;

    /* A tick that arrives while the previous one is still unconsumed means the
     * loop was busy for a whole period. Counting it rather than queueing it
     * keeps the loop from seeing more than one tick per wait. Missed model
     * deadlines are measured by run() itself, in missed_steps. */
    if (p_ctrl->tick_pending)
    {
        p_ctrl->missed_ticks++;
    }

    p_ctrl->tick_pending = true;
}

/**********************************************************************************************************************
 * API
 *********************************************************************************************************************/

static fsp_err_t rm_pictorus_open (rm_pictorus_ctrl_t * const p_api_ctrl, rm_pictorus_cfg_t const * const p_cfg)
{
    rm_pictorus_instance_ctrl_t * p_ctrl = (rm_pictorus_instance_ctrl_t *) p_api_ctrl;

    FSP_ASSERT(NULL != p_ctrl);
    FSP_ASSERT(NULL != p_cfg);
    FSP_ASSERT(NULL != p_cfg->p_bindings);
    FSP_ASSERT(NULL != p_cfg->p_bindings->p_time_base);
    FSP_ERROR_RETURN(RM_PICTORUS_OPEN != p_ctrl->open, FSP_ERR_ALREADY_OPEN);

    p_ctrl->p_cfg           = p_cfg;
    p_ctrl->p_build_id      = pictorus_rt_build_id();
    p_ctrl->timestep_us     = pictorus_rt_fundamental_timestep_us();
    p_ctrl->tick_pending    = false;
    p_ctrl->missed_ticks    = 0U;
    p_ctrl->missed_steps    = 0U;
    p_ctrl->elapsed_periods = 0U;

    FSP_ERROR_RETURN(0U != p_ctrl->timestep_us, FSP_ERR_INVALID_ARGUMENT);

    /* Timer first: the model's constructors may read the clock, and a Pictorus
     * block that samples time before the time base is characterised would get
     * a division by zero. */
    timer_instance_t const * p_timer = p_cfg->p_bindings->p_time_base;
    timer_info_t             info    = {0};

    /*
     * The time base must raise an interrupt. Its callback is the only thing 
     * that increments `elapsed_periods`, and without that the counter read 
     * below is just the offset within one period.
     *
     * Checked here so that it is a clear failure at startup instead.
     */
    FSP_ERROR_RETURN(FSP_INVALID_VECTOR != p_timer->p_cfg->cycle_end_irq,
                     FSP_ERR_IRQ_BSP_DISABLED);

    fsp_err_t err = p_timer->p_api->open(p_timer->p_ctrl, p_timer->p_cfg);
    FSP_ERROR_RETURN(FSP_SUCCESS == err || FSP_ERR_ALREADY_OPEN == err, err);

    err = p_timer->p_api->infoGet(p_timer->p_ctrl, &info);
    FSP_ERROR_RETURN(FSP_SUCCESS == err, err);
    FSP_ERROR_RETURN(0U != info.clock_frequency, FSP_ERR_INVALID_HW_CONDITION);

    p_ctrl->timer_clock_hz      = info.clock_frequency;
    p_ctrl->timer_period_counts = info.period_counts;
    p_ctrl->timer_direction     = info.count_direction;

    /* run() only looks at the clock when a tick wakes it, so it cannot meter a
     * timestep shorter than one time-base period. The period is rounded up to
     * whole microseconds, which for an integer timestep is the same test as
     * timestep < period_counts / clock_hz without the overflow of
     * multiplying the timestep out. */
    uint64_t const period_us =
        (((uint64_t) info.period_counts * 1000000ULL) + info.clock_frequency - 1U) / info.clock_frequency;
    FSP_ERROR_RETURN(p_ctrl->timestep_us >= period_us, FSP_ERR_INVALID_RATE);

    err = p_timer->p_api->callbackSet(p_timer->p_ctrl, rm_pictorus_timer_callback, p_ctrl, NULL);
    FSP_ERROR_RETURN(FSP_SUCCESS == err, err);

    /* Heap before the model: app_interface_new() allocates. */
    pictorus_rt_heap_init(p_cfg->p_heap, p_cfg->heap_bytes);

    /* Peripherals before the model, for the same reason: the model's I/O
     * wrappers are constructed inside app_interface_new(). */
    pictorus_rt_bind(p_cfg->p_bindings);

    p_ctrl->p_app = app_interface_new();
    FSP_ERROR_RETURN(NULL != p_ctrl->p_app, FSP_ERR_OUT_OF_MEMORY);

    err = p_timer->p_api->start(p_timer->p_ctrl);
    FSP_ERROR_RETURN(FSP_SUCCESS == err, err);

    p_ctrl->open = RM_PICTORUS_OPEN;

    return FSP_SUCCESS;
}

/* One time step, at the measured time. */
static fsp_err_t rm_pictorus_update (rm_pictorus_ctrl_t * const p_api_ctrl, double app_time_s)
{
    rm_pictorus_instance_ctrl_t * p_ctrl = (rm_pictorus_instance_ctrl_t *) p_api_ctrl;

    FSP_ASSERT(NULL != p_ctrl);
    FSP_ERROR_RETURN(RM_PICTORUS_OPEN == p_ctrl->open, FSP_ERR_NOT_OPEN);

    app_interface_update(p_ctrl->p_app, app_time_s);

    return FSP_SUCCESS;
}

/*
 * Sleep until the time base ticks, or the instance is closed, then consume the
 * tick.
 *
 * The flag check and the sleep run with interrupts globally disabled, so that a
 * tick landing between the check and the WFI (Wait For Interrupt) instruction
 * cannot be lost. On Cortex-M, an interrupt that becomes pending while
 * interrupts are disabled this way still wakes the core from WFI; its handler
 * just runs once interrupts are re-enabled. The global disable is the PRIMASK
 * register, via __disable_irq(), and the caller's previous setting is restored
 * afterwards.
 *
 * FSP_CRITICAL_SECTION_ENTER is not used here because a project can configure
 * it to mask interrupts by priority (the BASEPRI register) instead of globally,
 * and an interrupt masked by priority does not wake the core from WFI, so the
 * loop would sleep through the tick.
 *
 * On RA parts, WFI enters Sleep mode, in which peripheral clocks and so the
 * time-base timer keep running. That holds as long as nothing has selected the
 * deeper Software Standby mode (the SSBY bit of the SBYCR register, clear at
 * reset). That mode stops the timer, so no tick would ever wake the loop.
 */
static void rm_pictorus_wait_for_tick (rm_pictorus_instance_ctrl_t * const p_ctrl)
{
    uint32_t const primask = __get_PRIMASK();

    for (;;)
    {
        __disable_irq();

        if (p_ctrl->tick_pending || (RM_PICTORUS_OPEN != p_ctrl->open))
        {
            p_ctrl->tick_pending = false;
            __set_PRIMASK(primask);

            return;
        }

        __WFI();
        __set_PRIMASK(primask);
    }
}

/*
 * Step the model once per fundamental timestep until closed.
 *
 * Scheduled by deadline against measured time rather than by counting ticks,
 * so a timestep that is not a whole number of time-base periods still averages
 * out exactly; each step lands on the first tick at or after its deadline.
 */
static fsp_err_t rm_pictorus_run (rm_pictorus_ctrl_t * const p_api_ctrl)
{
    rm_pictorus_instance_ctrl_t * p_ctrl = (rm_pictorus_instance_ctrl_t *) p_api_ctrl;

    FSP_ASSERT(NULL != p_ctrl);
    FSP_ERROR_RETURN(RM_PICTORUS_OPEN == p_ctrl->open, FSP_ERR_NOT_OPEN);

    uint64_t const timestep_us = p_ctrl->timestep_us;

    /* The first step runs immediately; later deadlines follow from it. */
    uint64_t deadline_us = (uint64_t) (rm_pictorus_time_seconds(p_ctrl) * 1e6);

    while (RM_PICTORUS_OPEN == p_ctrl->open)
    {
        double const   now_s  = rm_pictorus_time_seconds(p_ctrl);
        uint64_t const now_us = (uint64_t) (now_s * 1e6);

        if (now_us >= deadline_us)
        {
            /* Late by one or more whole timesteps: those steps are dropped
             * rather than run back to back, which would only extend the
             * overrun. This step stands in for the latest of them. */
            uint64_t const skipped = (now_us - deadline_us) / timestep_us;
            p_ctrl->missed_steps += (uint32_t) skipped;
            deadline_us          += skipped * timestep_us;

            app_interface_update(p_ctrl->p_app, now_s);

            deadline_us += timestep_us;
        }

        rm_pictorus_wait_for_tick(p_ctrl);
    }

    return FSP_SUCCESS;
}

static fsp_err_t rm_pictorus_close (rm_pictorus_ctrl_t * const p_api_ctrl)
{
    rm_pictorus_instance_ctrl_t * p_ctrl = (rm_pictorus_instance_ctrl_t *) p_api_ctrl;

    FSP_ASSERT(NULL != p_ctrl);
    FSP_ERROR_RETURN(RM_PICTORUS_OPEN == p_ctrl->open, FSP_ERR_NOT_OPEN);

    /* Cleared first, so that a time-base interrupt arriving during teardown
     * sees a closed instance and a run() loop already on its way out. */
    p_ctrl->open = 0U;

    timer_instance_t const * p_timer = p_ctrl->p_cfg->p_bindings->p_time_base;
    p_timer->p_api->stop(p_timer->p_ctrl);

    app_interface_free(p_ctrl->p_app);
    p_ctrl->p_app = NULL;

    return FSP_SUCCESS;
}
