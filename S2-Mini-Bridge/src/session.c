#include <string.h>
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "mbedtls/platform_util.h"
#include "bridge.h"

// Only this module owns the state. Serialize transitions and time sampling;
// never call TinyUSB, sockets or wait for another task under this lock.
static portMUX_TYPE session_guard = portMUX_INITIALIZER_UNLOCKED;
static snapshot_t state;
static uint8_t psk[32], last_reason;
static TickType_t last;

static void end_locked(uint8_t reason)
{
    if (state.phase == S3_DOWN || state.phase == S3_CLOSING) return;
    state.phase = S3_CLOSING;
    last_reason = reason;
    diag_set(LAST_REASON, reason);
    mbedtls_platform_zeroize(psk, sizeof(psk));
}

// DRAINING retains exclusive ownership but has a separate, fixed deadline.
static bool renewable(uint8_t phase)
{
    return phase == S3_CLAIMED || phase == S3_SYNCED ||
           phase == S3_READY || phase == S3_ACTIVE;
}

static void expire_locked(TickType_t now)
{
    if (state.phase == S3_DRAINING && (TickType_t)(now - last) >= pdMS_TO_TICKS(2000)) {
        end_locked(END_DRAIN_TIMEOUT);
    }
    if (renewable(state.phase) &&
        (TickType_t)(now - last) >= pdMS_TO_TICKS(5000)) {
        end_locked(END_EXPIRED);
        diag_add(EXPIRED, 1);
    }
}

void report_link(const uint8_t *generation, const uint8_t *key)
{
    portENTER_CRITICAL(&session_guard);
    memset(&state, 0, sizeof(state));
    mbedtls_platform_zeroize(psk, sizeof(psk));
    if (generation) {
        memcpy(state.token, generation, 16);
        memcpy(psk, key, 32);
        state.phase = S3_ONLINE;
        diag_add(LINKS, 1);
    }
    portEXIT_CRITICAL(&session_guard);
}

snapshot_t session_snapshot(void)
{
    portENTER_CRITICAL(&session_guard);
    expire_locked(xTaskGetTickCount());
    snapshot_t copy = state;
    portEXIT_CRITICAL(&session_guard);
    return copy;
}

// The first terminal transition owns both diagnostics and socket disposition.
uint8_t session_end(uint8_t reason)
{
    portENTER_CRITICAL(&session_guard);
    end_locked(reason);
    uint8_t result = last_reason;
    portEXIT_CRITICAL(&session_guard);
    return result;
}

bool session_advance(uint8_t from, uint8_t to)
{
    portENTER_CRITICAL(&session_guard);
    expire_locked(xTaskGetTickCount());
    bool ok = state.phase == from && ((from == S3_CLAIMED && to == S3_SYNCED)
                                 || (from == S3_READY && to == S3_ACTIVE));
    if (ok) {
        state.phase = to;
        if (to == S3_ACTIVE) diag_add(SESSIONS, 1);
    }
    portEXIT_CRITICAL(&session_guard);
    return ok;
}

bool session_control(uint8_t op, uint16_t role, const uint8_t token[32])
{
    bool ok = false;
    portENTER_CRITICAL(&session_guard);
    TickType_t now = xTaskGetTickCount();
    expire_locked(now);
    if (op == CLAIM3 && !public_holding() && state.phase == S3_ONLINE && role >= 1 && role <= 4 &&
        !memcmp(token, state.token, 16) && memcmp(token+16, state.token+16, 16)) {
        memcpy(state.token, token, 32);
        state.role = role;
        state.phase = S3_CLAIMED;
        last = now;
        ok = true;
    } else if (!role && op == ABORT3 && state.phase == S3_DRAINING && !memcmp(token, state.token, 32)) {
        end_locked(END_ABORT);
        ok = true;
    } else if (role == 0 && renewable(state.phase) &&
               !memcmp(token, state.token, 32)) {
        if (op == KEEP3) {
            last = now;
            ok = true;
        } else if (op == READY3 && state.phase == S3_SYNCED) {
            state.phase = S3_READY;
            ok = true;
        } else if (op == CLOSE3 && state.phase == S3_ACTIVE) {
            state.phase = S3_DRAINING;
            last = now;
            mbedtls_platform_zeroize(psk, sizeof(psk));
            ok = true;
        } else if (op == CLOSE3 || op == ABORT3) {
            end_locked(op == CLOSE3 ? END_CLOSE : END_ABORT);
            ok = true;
        }
    }
    portEXIT_CRITICAL(&session_guard);
    return ok;
}

bool session_reply(uint8_t op, uint8_t *reply, uint16_t length)
{
    bool ok = false;
    portENTER_CRITICAL(&session_guard);
    expire_locked(xTaskGetTickCount());
    if (op == STATUS3 && length == 26) {
        reply[0] = 3;
        reply[1] = BRIDGE_AP;
        bool busy = renewable(state.phase) || state.phase == S3_DRAINING;
        reply[2] = state.phase == S3_ONLINE || busy;
        reply[3] = busy;
        memcpy(reply + 10, state.token, 16);
        ok = true;
    } else if (op == STATE3 && length == 34) {
        memcpy(reply, state.token, 32);
        reply[32] = state.phase;
        reply[33] = last_reason;
        ok = true;
    } else if (op == GRANT3 && length == 64 && state.phase == S3_CLAIMED) {
        memcpy(reply, state.token, 32);
        memcpy(reply + 32, psk, 32);
        ok = true;
    }
    portEXIT_CRITICAL(&session_guard);
    return ok;
}
