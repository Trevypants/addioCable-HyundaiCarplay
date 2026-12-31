#!/bin/sh
# tests/tune-keys.sh - Console TUNE switch (0x13A Up/Down, 0x13B Press -> Play/Pause) in CarPlay & Android Auto (ioniqApp#128).
set -eu
ROOT=$(cd "$(dirname "$0")/.." && pwd)
SRC=${1:-$ROOT/vendor/cpaac.c}
AAW=${2:-$ROOT/vendor/aawireless.c}
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT

# Extract the shipped TUNE switch block from vendor/cpaac.c
START_MARK='/* ---- Console TUNE switch remap'
END_MARK='/* the phone'\''s SETUP requests'
START_MARK="$START_MARK" END_MARK="$END_MARK" awk '
	index($0, ENVIRON["START_MARK"]) == 1 { on = 1 }
	on && index($0, ENVIRON["END_MARK"]) == 1 { exit }
	on { print }
' "$SRC" > "$TMP/tune.inc"

grep -q '^EXPORT int32_t _Z29CarPlayAppFrameworkPostButtonP26CarPlayAppFrameworkPrivatePhm' "$TMP/tune.inc" || {
	echo "FAIL: CarPlayAppFrameworkPostButton not extracted"; exit 1;
}
grep -q '^EXPORT _Bool _ZN11QMetaObject12invokeMethod' "$TMP/tune.inc" || {
	echo "FAIL: QMetaObject::invokeMethod not extracted"; exit 1;
}
grep -q '_ZN21CAndroidAutoInterface12sendKeyEventEji' "$AAW" || {
	echo "FAIL: CAndroidAutoInterface::sendKeyEvent GOT hook missing in vendor/aawireless.c"; exit 1;
}
grep -q 'aaw_hook_aa_send_key_event' "$AAW" || {
	echo "FAIL: aaw_hook_aa_send_key_event missing in vendor/aawireless.c"; exit 1;
}
grep -q 'aaw_ensure_tune_got_hook' "$AAW" || {
	echo "FAIL: aaw_ensure_tune_got_hook missing in vendor/aawireless.c"; exit 1;
}

cat > "$TMP/t.c" <<'EOF'
#define _GNU_SOURCE
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

#define EXPORT
#define ERR_PARAM (-6705)
#define L(...) do { } while (0)
#define TUNEKEY_CACHE_MS 1000.0

static int g_dis = 0;
static int disabled(void) { return g_dis; }

static double g_now_ms = 10000.0;
static double mono_ms(void) { return g_now_ms; }

static int g_got_hook_ensured = 0;
void aaw_ensure_tune_got_hook(void) { g_got_hook_ensured++; }

/* Mock backend modes for CarPlay / Android Auto / Background Radio */
enum { TARGET_NONE = 0, TARGET_CARPLAY = 1, TARGET_AA = 2 };
static int g_active_target = TARGET_NONE;

/* Capture real PostButton calls */
static int g_cp_calls;
static uint8_t g_cp_bytes[16];
static unsigned long g_cp_lens[16];
static int32_t mock_real_post_button(void *priv, unsigned char *buf, unsigned long len)
{
	(void)priv;
	if (g_cp_calls < 16) {
		g_cp_bytes[g_cp_calls] = (buf && len > 0) ? buf[0] : 0xff;
		g_cp_lens[g_cp_calls] = len;
	}
	g_cp_calls++;
	return 0;
}

/* Capture real CAndroidAutoInterface::sendKeyEvent calls (routed through cpaac_tune_rewrite_aa_key) */
static int g_aa_calls;
static unsigned int g_aa_keys[16];
static int g_aa_acts[16];
static void mock_real_aa_send_key(void *iface, unsigned int keycode, int action)
{
	(void)iface;
	if (g_aa_calls < 16) {
		g_aa_keys[g_aa_calls] = keycode;
		g_aa_acts[g_aa_calls] = action;
	}
	g_aa_calls++;
}

int cpaac_tune_rewrite_aa_key(unsigned int *keycode, int action);
static void mock_aa_got_hook(void *iface, unsigned int keycode, int action)
{
	if (!disabled()) {
		(void)cpaac_tune_rewrite_aa_key(&keycode, action);
	}
	mock_real_aa_send_key(iface, keycode, action);
}

/* Forward declaration of exported PostButton wrapper from tune.inc */
EXPORT int32_t _Z29CarPlayAppFrameworkPostButtonP26CarPlayAppFrameworkPrivatePhm(
	void *priv, unsigned char *buf, unsigned long len);

/* Capture real QMetaObject::invokeMethod calls and simulate AppProjection's 0x138/0x137 handlers */
typedef struct { const void *data; const char *name; } MockQArg;
static int g_inv_calls;
static char g_inv_members[32][32];
static int g_inv_keys[32];
static int g_inv_stats[32];

static _Bool mock_real_invoke(
	void *obj, const char *member, int conn_type,
	MockQArg ret,
	MockQArg v0, MockQArg v1, MockQArg v2, MockQArg v3, MockQArg v4,
	MockQArg v5, MockQArg v6, MockQArg v7, MockQArg v8, MockQArg v9)
{
	(void)obj; (void)conn_type; (void)ret;
	(void)v2; (void)v3; (void)v4; (void)v5; (void)v6; (void)v7; (void)v8; (void)v9;
	int key = (v0.data && v0.name && strcmp(v0.name, "int") == 0) ? *(const int *)v0.data : -999;
	int st  = (v1.data && v1.name && strcmp(v1.name, "int") == 0) ? *(const int *)v1.data : -999;
	if (g_inv_calls < 32) {
		snprintf(g_inv_members[g_inv_calls], sizeof g_inv_members[0], "%s", member ? member : "");
		g_inv_keys[g_inv_calls] = key;
		g_inv_stats[g_inv_calls] = st;
	}
	g_inv_calls++;

	/* Simulate AppProjection CCarPlayCtrl / CAAPCtrl handling of 0x138 (NEXT) & 0x137 (PREV) */
	if (member && strcmp(member, "faceplatekey") == 0 && (key == 0x138 || key == 0x137)) {
		if (g_active_target == TARGET_CARPLAY) {
			unsigned char b = (st == 1) ? ((key == 0x138) ? 0x02u : 0x04u) : 0x00u;
			_Z29CarPlayAppFrameworkPostButtonP26CarPlayAppFrameworkPrivatePhm((void *)0x1, &b, 1);
		} else if (g_active_target == TARGET_AA) {
			unsigned int kc = (key == 0x138) ? 0x57u : 0x58u;
			int act = (st == 1) ? 0 : 1;
			mock_aa_got_hook((void *)0x2, kc, act);
		}
		/* TARGET_NONE simulates background FM/DAB radio: AppProjection does not post HID/AA keys */
	}
	return 1;
}

static void *next(const char *sym)
{
	if (strcmp(sym, "_Z29CarPlayAppFrameworkPostButtonP26CarPlayAppFrameworkPrivatePhm") == 0)
		return (void *)mock_real_post_button;
	if (strcmp(sym, "_ZN11QMetaObject12invokeMethodEP7QObjectPKcN2Qt14ConnectionTypeE22QGenericReturnArgument16QGenericArgumentS7_S7_S7_S7_S7_S7_S7_S7_S7_") == 0)
		return (void *)mock_real_invoke;
	return NULL;
}

#include "tune.inc"

static int bad;
#define CHECK(c, m) do { int ok_ = !!(c); printf("%s: %s\n", ok_ ? "ok" : "FAIL", m); bad |= !ok_; } while (0)

static void reset_counts(void)
{
	g_inv_calls = 0;
	g_cp_calls = 0;
	g_aa_calls = 0;
}

static void write_mode(const char *path, const char *val)
{
	if (!val) { unlink(path); return; }
	int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
	if (fd >= 0) { (void)!write(fd, val, strlen(val)); close(fd); }
}

static _Bool send_fp(int key, int status)
{
	QGenArg zero = { NULL, NULL };
	QGenArg v0 = { &key, "int" };
	QGenArg v1 = { &status, "int" };
	return _ZN11QMetaObject12invokeMethodEP7QObjectPKcN2Qt14ConnectionTypeE22QGenericReturnArgument16QGenericArgumentS7_S7_S7_S7_S7_S7_S7_S7_S7_(
		(void *)0xdead, "faceplatekey", 0, zero, v0, v1, zero, zero, zero, zero, zero, zero, zero, zero);
}

int main(void)
{
	QGenArg zero = { NULL, NULL };

	/* 1. Default (no mode files): 0x13A and 0x13B pass straight through untouched */
	write_mode(TUNEKEY_MODE_A, NULL);
	write_mode(TUNEKEY_MODE_B, NULL);
	g_active_target = TARGET_CARPLAY;
	reset_counts();
	CHECK(send_fp(0x13A, 1) == 1 && g_inv_calls == 1 && g_inv_keys[0] == 0x13A && g_inv_stats[0] == 1,
	      "off (missing): 0x13A passes through");
	reset_counts();
	CHECK(send_fp(0x13B, 1) == 1 && g_inv_calls == 1 && g_inv_keys[0] == 0x13B && g_inv_stats[0] == 1,
	      "off (missing): 0x13B passes through");

	/* 2. up_next via primary path (ioniqapp/tunekey_mode): +1 -> 0x138, -1 and 0xFF -> 0x137 */
	write_mode(TUNEKEY_MODE_A, "up_next\n");
	g_now_ms += 2000.0;
	reset_counts();
	CHECK(send_fp(0x13A, 1) == 1 && g_inv_calls == 2 &&
	      g_inv_keys[0] == 0x138 && g_inv_stats[0] == 1 &&
	      g_inv_keys[1] == 0x138 && g_inv_stats[1] == 2 &&
	      g_cp_calls == 2 && g_cp_bytes[0] == 0x02 && g_cp_bytes[1] == 0x00,
	      "up_next: 0x13A +1 -> 0x138 press+rel (CarPlay Scan Next 0x02/0x00)");

	reset_counts();
	CHECK(send_fp(0x13A, -1) == 1 && g_inv_calls == 2 &&
	      g_inv_keys[0] == 0x137 && g_inv_stats[0] == 1 &&
	      g_inv_keys[1] == 0x137 && g_inv_stats[1] == 2 &&
	      g_cp_calls == 2 && g_cp_bytes[0] == 0x04 && g_cp_bytes[1] == 0x00,
	      "up_next: 0x13A -1 -> 0x137 press+rel (CarPlay Scan Prev 0x04/0x00)");

	reset_counts();
	CHECK(send_fp(0x13A, 0xFF) == 1 && g_inv_calls == 2 &&
	      g_inv_keys[0] == 0x137 && g_inv_stats[0] == 1 &&
	      g_inv_keys[1] == 0x137 && g_inv_stats[1] == 2,
	      "up_next: 0x13A 0xFF (unsigned-widened -1) -> 0x137 press+rel");

	reset_counts();
	CHECK(send_fp(0x13A, 0) == 1 && g_inv_calls == 0,
	      "up_next: 0x13A status=0 suppressed cleanly");

	/* 3. up_prev via fallback path (om/iap2/tunekey_mode): +1 -> 0x137, -1 -> 0x138 */
	write_mode(TUNEKEY_MODE_A, NULL);
	write_mode(TUNEKEY_MODE_B, "up_prev\n");
	g_now_ms += 2000.0;
	g_active_target = TARGET_AA;
	reset_counts();
	CHECK(send_fp(0x13A, 1) == 1 && g_inv_calls == 2 &&
	      g_inv_keys[0] == 0x137 && g_inv_keys[1] == 0x137 &&
	      g_aa_calls == 2 && g_aa_keys[0] == 0x58 && g_aa_acts[0] == 0 &&
	      g_aa_keys[1] == 0x58 && g_aa_acts[1] == 1,
	      "up_prev (fallback file): 0x13A +1 -> 0x137 (AA KEYCODE_MEDIA_PREVIOUS 0x58)");

	reset_counts();
	CHECK(send_fp(0x13A, -1) == 1 && g_inv_calls == 2 &&
	      g_inv_keys[0] == 0x138 && g_inv_keys[1] == 0x138 &&
	      g_aa_calls == 2 && g_aa_keys[0] == 0x57 && g_aa_acts[0] == 0 &&
	      g_aa_keys[1] == 0x57 && g_aa_acts[1] == 1,
	      "up_prev: 0x13A -1 -> 0x138 (AA KEYCODE_MEDIA_NEXT 0x57)");

	/* 4. 0x13B Press/Hold/Release -> CarPlay Play/Pause (0x08 -> 0x00) */
	g_active_target = TARGET_CARPLAY;
	reset_counts();
	CHECK(send_fp(0x13B, 1) == 1 && g_got_hook_ensured > 0 &&
	      g_inv_calls == 1 && g_inv_keys[0] == 0x138 && g_inv_stats[0] == 1 &&
	      g_cp_calls == 1 && g_cp_bytes[0] == 0x08 && g_cp_lens[0] == 1,
	      "CarPlay 0x13B press(1) -> HID Play/Pause 0x08");
	CHECK(send_fp(0x13B, 3) == 1 && g_inv_calls == 1 && g_cp_calls == 1,
	      "CarPlay 0x13B hold(3) suppressed (no repeat toggle)");
	CHECK(send_fp(0x13B, 2) == 1 &&
	      g_inv_calls == 2 && g_inv_keys[1] == 0x138 && g_inv_stats[1] == 2 &&
	      g_cp_calls == 2 && g_cp_bytes[1] == 0x00,
	      "CarPlay 0x13B release(2) -> HID release 0x00");

	/* 5. 0x13B Press/Release & long-hold cancel (-1) -> Android Auto Play/Pause (0x55) */
	g_active_target = TARGET_AA;
	reset_counts();
	CHECK(send_fp(0x13B, 1) == 1 &&
	      g_aa_calls == 1 && g_aa_keys[0] == 0x55 && g_aa_acts[0] == 0,
	      "AA 0x13B press(1) -> KEYCODE_MEDIA_PLAY_PAUSE (0x55, down=0)");
	CHECK(send_fp(0x13B, 2) == 1 &&
	      g_aa_calls == 2 && g_aa_keys[1] == 0x55 && g_aa_acts[1] == 1,
	      "AA 0x13B release(2) -> KEYCODE_MEDIA_PLAY_PAUSE (0x55, up=1)");

	reset_counts();
	CHECK(send_fp(0x13B, 1) == 1 && g_aa_calls == 1 && g_aa_keys[0] == 0x55 && g_aa_acts[0] == 0,
	      "AA 0x13B press(1) before long-hold cancel");
	CHECK(send_fp(0x13B, -1) == 1 && g_aa_calls == 2 && g_aa_keys[1] == 0x55 && g_aa_acts[1] == 1,
	      "AA 0x13B cancel(-1) releases Play/Pause cleanly");

	/* Normal SWRC 0x138 NEXT still sends 0x57 on AA and 0x02 on CarPlay (not rewritten!) */
	reset_counts();
	CHECK(send_fp(0x138, 1) == 1 && g_aa_calls == 1 && g_aa_keys[0] == 0x57 && g_aa_acts[0] == 0,
	      "normal SWRC 0x138 untouched on AA (0x57)");
	g_active_target = TARGET_CARPLAY;
	reset_counts();
	CHECK(send_fp(0x138, 1) == 1 && g_cp_calls == 1 && g_cp_bytes[0] == 0x02,
	      "normal SWRC 0x138 untouched on CarPlay (0x02)");

	/* 6. Background FM/DAB radio (projection inactive): AppProjection guard ignores 0x138 -> 0 HID/AA calls */
	g_active_target = TARGET_NONE;
	reset_counts();
	CHECK(send_fp(0x13B, 1) == 1 && send_fp(0x13B, 2) == 1 && g_cp_calls == 0 && g_aa_calls == 0,
	      "background radio / inactive projection: 0x13B emits 0 CarPlay/AA key events");

	/* 7. Unrelated invokeMethod member passes straight through with zero interference */
	reset_counts();
	CHECK(_ZN11QMetaObject12invokeMethodEP7QObjectPKcN2Qt14ConnectionTypeE22QGenericReturnArgument16QGenericArgumentS7_S7_S7_S7_S7_S7_S7_S7_S7_(
		(void *)0xdead, "goToPPScreen", 0, zero, zero, zero, zero, zero, zero, zero, zero, zero, zero, zero) == 1 &&
	      g_inv_calls == 1 && strcmp(g_inv_members[0], "goToPPScreen") == 0,
	      "unrelated invokeMethod passes straight through");

	/* 8. cpaac.off kill switch disables remapping completely */
	g_dis = 1;
	g_active_target = TARGET_CARPLAY;
	reset_counts();
	CHECK(send_fp(0x13A, 1) == 1 && g_inv_calls == 1 && g_inv_keys[0] == 0x13A && g_cp_calls == 0,
	      "cpaac.off disables 0x13A remapping");
	reset_counts();
	CHECK(send_fp(0x13B, 1) == 1 && g_inv_calls == 1 && g_inv_keys[0] == 0x13B && g_cp_calls == 0,
	      "cpaac.off disables 0x13B remapping");

	return bad;
}
EOF

${CC:-cc} -Wall -Wextra -Werror \
	-DTUNEKEY_MODE_A="\"$TMP/ioniqapp_tunekey\"" \
	-DTUNEKEY_MODE_B="\"$TMP/om_tunekey\"" \
	-I"$TMP" "$TMP/t.c" -o "$TMP/t" -lpthread
"$TMP/t"
