#!/usr/bin/env python3
"""Performance-mode labels for the harness scripts (docs/designs/perfmode.md section 4).

A performance-mode FPS (the game rendered below the screen's size and upscaled, or with generated frames) is never a
native FPS. Every FPS record a harness writes carries "perfmode", one label in the format of
crates/vmmate-upscale/src/profile.rs Perf::label: "perfmode=off" or "perfmode=<mode> scale=<n>". Summaries key on
it, a ratio or verdict between two different labels is "mode-mismatch" (never a speedup), and every printed row
names the mode when it is not off. A record without the field predates performance modes: it is "perfmode=off".

The launch's request travels in the controller's environment (bench-vs's Mcp drops every VMMATE*/VMMATE* variable
of the harness, so the request is passed as the session's extra_env): requested() returns it, always with
VMMATE_PERFMODE set ("0" unless a mode is asked for), so a title profile's mode never leaks into a native A/B (the
controller's own VMMATE_PERFMODE wins over the profile).

  perfmode.py selftest
"""
import os
import sys

MODES = ("off", "spatial", "temporal", "interp")
OFF = "perfmode=off"
DEFAULT_SCALE = 67
ENV_MODE, ENV_SCALE, ENV_INTERP, ENV_MIN_FPS = "VMMATE_PERFMODE", "VMMATE_UPSCALE_SCALE", "VMMATE_PERFMODE_INTERP", \
    "VMMATE_PERFMODE_MIN_FPS"
ENV_SCALER = "VMMATE_PERFMODE_SCALER"  # metalfx (default) | fused: the present scaler A/B (perfmode.md section 2b)
MISMATCH = "mode-mismatch"
WINDOW_KEYS = ("perfmode", "fps_rendered", "fps_generated", "fps_displayed", "generated", "upscaled", "gen_skipped")


def parse_mode(raw):
    """profile.rs PerfMode::parse: "", 0, off and none are off; an unknown word raises (the harness never runs a
    mode by accident; the controller itself falls back to off)."""
    w = str(raw if raw is not None else "").strip().lower()
    if w in ("", "0", "off", "none"):
        return "off"
    if w in MODES:
        return w
    raise ValueError(f"unknown performance mode {raw!r}: off|spatial|temporal|interp")


def scale_of(raw=None):
    """VMMATE_UPSCALE_SCALE as the controller reads it: 50-99, else 67."""
    try:
        v = int(str(raw).strip())
    except (TypeError, ValueError):
        return DEFAULT_SCALE
    return v if 50 <= v <= 99 else DEFAULT_SCALE


def label(mode, scale=None):
    """The one label: "perfmode=off" or "perfmode=<mode> scale=<n>"."""
    mode = parse_mode(mode)
    return OFF if mode == "off" else f"perfmode={mode} scale={scale_of(scale)}"


def label_of_word(word):
    """profile.rs label_of: the label of a perf record word (mode | scale << 8; 0 or an unknown code is off)."""
    word = int(word or 0)
    code = word & 0xff
    return OFF if code == 0 or code >= len(MODES) else f"perfmode={MODES[code]} scale={word >> 8}"


def requested(raw=None, environ=None):
    """The launch's request from the harness knob raw (a mode word, None = off): {"mode", "label", "env"}. env is
    what the controller's environment gets: VMMATE_PERFMODE always, and for a mode the scale and generator knobs
    the harness's own environment sets."""
    environ = os.environ if environ is None else environ
    mode = parse_mode(raw)
    env = {ENV_MODE: "0" if mode == "off" else mode}
    scale = None
    if mode != "off":
        scale = scale_of(environ.get(ENV_SCALE))
        for k in (ENV_SCALE, ENV_INTERP, ENV_MIN_FPS, ENV_SCALER):
            if environ.get(k):
                env[k] = environ[k]
    return {"mode": mode, "label": label(mode, scale), "env": env}


def of(rec):
    """The label of a record (one without the field is native)."""
    return (rec or {}).get("perfmode") or OFF


def is_off(lab):
    return (lab or OFF) == OFF


def suffix(lab):
    """"@perfmode=spatial scale=67" for a summary key, "" when off (a native key keeps its old spelling)."""
    return "" if is_off(lab) else "@" + lab


def split_key(key):
    """(key without the mode, label) of a summary key built with suffix()."""
    head, sep, lab = key.partition("@perfmode=")
    return (head, "perfmode=" + lab) if sep else (key, OFF)


def tag(lab):
    """" [perfmode=spatial scale=67]" for a heading or row, "" when off."""
    return "" if is_off(lab) else f" [{lab}]"


def compare(a, b):
    """None when two labels may be compared; else the "mode-mismatch" text that replaces the ratio or verdict."""
    a, b = a or OFF, b or OFF
    return None if a == b else f"{MISMATCH}: {a} vs {b}"


def ratio(x, a, y, b):
    """x / y, or None when either is missing or the labels differ (never a speedup across modes)."""
    if not x or not y or compare(a, b):
        return None
    return x / y


def measured(answer, window=None):
    """What the controller's frame_stats answer says: {"run": its top-level perfmode, "window": the window's
    perfmode, fps_rendered, fps_generated, fps_displayed, generated, upscaled, gen_skipped that are present}; None when it says
    nothing (an older controller, or perfmode off for the windows: the per-window fields exist only while a mode
    is on)."""
    out = {}
    if isinstance(answer, dict) and answer.get("perfmode") is not None:
        out["run"] = answer["perfmode"]
    win = {k: window[k] for k in WINDOW_KEYS if isinstance(window, dict) and window.get(k) is not None}
    if win:
        out["window"] = win
    return out or None


def reconcile(rec, meas, via_frame_stats=None):
    """rec["perfmode"] (the request) against what the controller measured. A measured mode other than off wins (the
    number is not native); every disagreement is kept in rec["perfmode_mismatch"]. A mode requested and frame_stats
    used but no measured label is rec["perfmode_unverified"]. meas is rec["perfmode_measured"]."""
    req = of(rec)
    got = (meas or {}).get("run")
    if isinstance(got, dict):
        got = got.get("label")
    if got is None:
        if via_frame_stats is None:
            via_frame_stats = (rec.get("fps_used") or rec.get("fps_src")) == "frame_stats"
        if not is_off(req) and via_frame_stats:
            rec["perfmode_unverified"] = True
        return rec
    if got != req:
        rec["perfmode_mismatch"] = {"requested": req, "measured": got}
        if not is_off(got):
            rec["perfmode"] = got
    return rec


def display(rec):
    """How a record's FPS reads in a table: the rendered rate, and for a generating mode the displayed one apart."""
    fps = (rec.get("fps") or {}).get("median")
    disp = (rec.get("fps_displayed") or {}).get("median")
    lab = of(rec)
    if fps is None:
        return "-" + tag(lab)
    if disp is not None and disp != fps:
        return f"rendered {fps} / displayed {disp}{tag(lab)}"
    return f"{fps}{tag(lab)}"


def selftest():
    assert parse_mode(None) == parse_mode("") == parse_mode("0") == parse_mode(" OFF ") == parse_mode("none") == "off"
    assert parse_mode("Interp") == "interp"
    try:
        parse_mode("fast")
        raise AssertionError("an unknown mode must raise")
    except ValueError:
        pass
    assert scale_of(None) == scale_of("49") == scale_of("100") == scale_of("x") == 67 and scale_of(" 75 ") == 75
    assert label("off") == OFF == label(None) and label("spatial") == "perfmode=spatial scale=67"
    assert label("temporal", "50") == "perfmode=temporal scale=50" and label("interp", "7") == "perfmode=interp scale=67"
    assert label_of_word(0) == OFF and label_of_word(1 | 67 << 8) == "perfmode=spatial scale=67"
    assert label_of_word(3 | 75 << 8) == "perfmode=interp scale=75" and label_of_word(9 | 67 << 8) == OFF
    r = requested(None, {"VMMATE_UPSCALE_SCALE": "50"})
    assert r == {"mode": "off", "label": OFF, "env": {"VMMATE_PERFMODE": "0"}}, r
    r = requested("spatial", {})
    assert r["env"] == {"VMMATE_PERFMODE": "spatial"} and r["label"] == "perfmode=spatial scale=67", r
    r = requested("interp", {"VMMATE_UPSCALE_SCALE": "75", "VMMATE_PERFMODE_MIN_FPS": "40", "PATH": "/bin"})
    assert r["label"] == "perfmode=interp scale=75" and r["env"] == {
        "VMMATE_PERFMODE": "interp", "VMMATE_UPSCALE_SCALE": "75", "VMMATE_PERFMODE_MIN_FPS": "40"}, r
    r = requested("spatial", {"VMMATE_PERFMODE_SCALER": "fused"})
    assert r["env"] == {"VMMATE_PERFMODE": "spatial", "VMMATE_PERFMODE_SCALER": "fused"}, r
    assert requested("off", {"VMMATE_PERFMODE_SCALER": "fused"})["env"] == {"VMMATE_PERFMODE": "0"}
    assert of({}) == of({"perfmode": None}) == OFF and of({"perfmode": "perfmode=interp scale=67"}).endswith("scale=67")
    assert suffix(OFF) == "" and suffix("perfmode=spatial scale=67") == "@perfmode=spatial scale=67"
    assert split_key("a@norev@perfmode=spatial scale=67") == ("a@norev", "perfmode=spatial scale=67")
    assert split_key("a@norev") == ("a@norev", OFF) and tag(OFF) == "" and tag("perfmode=x scale=5") == " [perfmode=x scale=5]"
    spatial = "perfmode=spatial scale=67"
    assert compare(OFF, OFF) is None and compare(spatial, spatial) is None
    assert compare(spatial, OFF) == "mode-mismatch: perfmode=spatial scale=67 vs perfmode=off"
    assert compare(spatial, "perfmode=spatial scale=50").startswith(MISMATCH) and compare(None, OFF) is None
    assert ratio(140, spatial, 70, OFF) is None and ratio(140, OFF, 70, OFF) == 2 and ratio(None, OFF, 70, OFF) is None
    assert measured({"windows": []}, {"fps": 60}) is None and measured(None, None) is None
    w = {"fps": 40, "perfmode": spatial, "fps_rendered": 40.0, "fps_displayed": 80.0, "generated": 5}
    m = measured({"perfmode": spatial}, w)
    assert m == {"run": spatial, "window": {"perfmode": spatial, "fps_rendered": 40.0, "fps_displayed": 80.0,
                                           "generated": 5}}, m
    rec = {"perfmode": OFF, "fps_used": "frame_stats"}  # requested off, the controller says spatial: not native
    reconcile(rec, m)
    assert rec["perfmode"] == spatial and rec["perfmode_mismatch"] == {"requested": OFF, "measured": spatial}, rec
    rec = {"perfmode": spatial, "fps_used": "frame_stats"}  # requested spatial, the controller says off
    reconcile(rec, {"run": OFF})
    assert rec["perfmode"] == spatial and rec["perfmode_mismatch"]["measured"] == OFF, rec
    rec = {"perfmode": spatial, "fps_used": "frame_stats"}  # an old controller: nothing measured
    reconcile(rec, None)
    assert rec["perfmode_unverified"] is True and "perfmode_mismatch" not in rec
    assert "perfmode_unverified" not in reconcile({"perfmode": spatial, "fps_used": "wine_fps"}, None)
    assert "perfmode_mismatch" not in reconcile({"perfmode": spatial}, {"run": spatial})
    assert display({"fps": {"median": 60}}) == "60"
    assert display({"perfmode": spatial, "fps": {"median": 40}}) == "40 [perfmode=spatial scale=67]"
    assert display({"perfmode": "perfmode=interp scale=67", "fps": {"median": 40}, "fps_displayed": {"median": 80}}) == \
        "rendered 40 / displayed 80 [perfmode=interp scale=67]"
    print("perfmode selftest ok")


if __name__ == "__main__":
    if sys.argv[1:] == ["selftest"]:
        selftest()
    else:
        sys.exit(__doc__)
