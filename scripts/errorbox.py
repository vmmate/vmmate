#!/usr/bin/env python3 -I
"""errorbox: is the window a compat-v1 run ended on the app's real UI, or the app's own error box?

compat-v1 graded a run "works" when a window matching the app's check.window showed, painted and closed
cleanly. Blender 5.2.3 (2026-10-28 onwards) showed only its own box "Blender - Unsupported Graphics Card
Configuration ... OpenGL 4.3 or higher is required": the box's title matched "Blender", its text painted, and
WM_CLOSE on it ended blender.exe, so every check passed. This module is the rule that catches that, as pure
functions over a run record and its suite entry (no controller, no files): compat-v1.py grades with it, and
compat-v1-regrade-errbox.py replays it over stored results. Every field is checked for its type first (norm), so a
malformed record grades as having no evidence instead of raising.

A window's evidence (what compat-v1 records for it):
  title, class, size [w, h], hwnd, owner (GetParent: the owner of a top-level window, 0 for none), enabled, hung,
  and, when compat-v1 probed it (a suspicious window, see suspicious()): controls ([{class, visible}] of its
  children), buttons (captions of its visible button children, & removed: Win32 Button, WinForms
  WindowsForms10.BUTTON.*, Delphi TButton/TBitBtn), text (visible static texts and painted text), controls_ok and
  text_ok (whether each probe call answered), probe_error (the controls call failed).
Records written before 2026-11-12 hold only the main window's title (window_title) and its screenshot.

The rule (grade):
  1. The app's own expectation (suite entry "expect"), when it has one:
       allow      regex: a window title that is the app's legitimate first window (a licence box, an update
                  prompt, a first-run wizard); never judged by the general rule. The app's "dismiss" windows
                  are allowed the same way.
       title_not  regex: a main window whose title matches is an error box.
       min_size   [w, h]: the main window at the end of the hold is at least this big; smaller is an error box.
  2. The general rule: a window is an error box when it is box-shaped (shape()) and its title, outside the part
     that matches the app's check.window and outside document names, names a failure (FAIL_PHRASE); or, when that
     part of the title is generic (nothing, "Error", "Warning"), its text does, and then every visible button must
     be a box answer (OK, Close, Exit, Quit, Cancel, Yes, No, Retry, Abort, Ignore, Continue, Help, Details), so a
     wizard (Back, Next) or a launcher (Play, Options) never counts. Input controls are judged on visible children
     only. A window known to be large or to hold visible input controls is never an error box by the general rule;
     a named dialog ("Tip of the Day") is judged on its title only; a failed probe never makes a window a box (its
     shape is unknown and its text unused).
  The graded window is the app's main window at the end of the hold (hold_main), else the one found at launch
  (main_window), else the old records' window_title. Another error box up at the end of the hold:
     modal (owned by the main window, or the main window disabled) over a main window that never painted, or whose
     action failed: the run fails (rule "modal ...");
     otherwise (non-modal, or modal over a main window that painted and whose action passed or that has none):
     a gap (error_dialog).
  On an offline environment (vmmate's, offline by default) a box other than the main window whose message is about
  a network act and nothing else (network_in: every clause of it that names a failure also names a network act,
  NET_PHRASE: check for updates, connect to / contact / reach a server, service, the internet or a host name, a name
  that could not be resolved, an HTTP status, an SSL/TLS or certificate error, check your internet connection,
  verify your license, sign in, download failed, ...; never the nouns connect, network, internet or offline
  alone) is the sandbox, not the app: a failing one becomes needs_network (box["network"] = the phrase that
  decided it) whatever the app's network flag, and a non-failing one is a gap of its own kind (network_notice).
  The network rule never applies to the main window: a main window that is an error box fails on every arm, so a
  GPU or driver failure ("Unable to initialize Direct3D 11. Please update your graphics driver") is never moved to
  needs_network on the offline arm only.
  The second launch's main window (warm_main_window) is judged the same way: an error box there is a gap (warm).
An error box is verdict "fails", stage "error_box", with r["error_box"] = {rule, title, class, size, text,
buttons, phrase, where, network}: a stage of "fails", so every consumer (headline, diff, panel classes, the
compatibility list, build-compatdb) counts it as a failure with no change to its verdict tables.
The phrase lists are English only (a localised box is missed unless its title carries an English phrase).
"""
import json
import re
import struct
import sys

FAIL_PHRASE = re.compile(
    r"\b(unsupported|not supported|(is|are) required|requires? (a |an )?(newer|higher|later|more recent)"
    r"|failed to|failed(?=\s*(?:$|[.!?:;,](?=\s|$)|\(|(?:with|because|due|while|when|during|for|on|at|again|unexpectedly)\b))"
    r"|failure|cannot|can'?t|could ?not|couldn'?t|unable to|error|fatal|exception|crash(ed)?"
    r"|insufficient|incompatible|not found|missing|has stopped|not responding|access violation"
    r"|not a valid|0x[0-9a-f]{8}|hresult|(?:a |an )?problem (?:has )?occurred|abnormal(?:ly)?|invalid pixel format"
    # "not available" only for what a program needs to start (a graphics API, a CPU feature): an ordinary prompt
    # ("Online help is not available") or a working app's status text must not fail it
    r"|(?:opengl|direct3d|d3d\d*|directx|vulkan|metal|shader model|pixel format|sse\d*|avx\d*|gpu|graphics (?:card|driver))"
    r"\b(?:(?!\.\s)[^|\n]){0,40}\bnot available"
    # German, French, Spanish: the common words of an error box (title or text)
    r"|fehler|konnte nicht|wurde nicht gefunden|nicht unterstützt|fehlgeschlagen"
    r"|erreur|impossible de|introuvable|échec|n'a pas pu"
    r"|no se pudo|no se puede|no se encontró)\b", re.I)
# the sandbox's own doing on an offline environment: a box about the network is not the app failing
# A phrase naming a network act, never a noun alone: "connect", "network", "internet" and "offline" also name local
# things ("connect to the database C:\\...\\library.db", "the network subsystem", "the network path to the save
# folder"), and "update" and "online" a driver or documentation hint. "connect to", "contact", "reach" need a remote
# object: a server, host, service, the internet, or a host name or URL.
_REMOTE = (r"(?:(?:the|our|a|an|your)\s+)?(?:(?:remote|update|license|licensing|activation|game|download|online"
           r"|authentication|login|master|matchmaking|web|proxy|content|cloud|patch|registration)\s+)*"
           r"(?:servers?|hosts?|internet|services?|web ?sites?|cloud)\b"
           r"|https?://\S+|(?:[a-z0-9-]+\.)+(?:com|net|org|io|info|biz|co|de|uk|fr|ru|jp|cn|eu|us|gg|tv|me|app|dev)\b")
_NEG = r"(?:could\s?n[o']t|cannot|can'?t|unable to|failed to)"
NET_PHRASE = re.compile(
    r"\b(?:"
    r"check(?:ing)? for (?:new )?updates?|update (?:check|server)|(?:download(?:ing)?|update) failed|" + _NEG + r" download"
    r"|connect(?:ing|ed)? to (?:" + _REMOTE + r")|connection to (?:" + _REMOTE + r")"
    r"|(?:contact(?:ing)?|reach(?:ing)?|download(?:ing)? from) (?:" + _REMOTE + r")"
    r"|(?:servers?|hosts?) (?:could\s?n[o']t|cannot|can'?t) be (?:reached|contacted|resolved)"
    r"|(?:remote )?(?:name|host ?name|address) (?:could\s?n[o']t|cannot|can'?t) be resolved|" + _NEG + r" resolve"
    r"|name resolution|host not found|unknown host|no such host|dns"
    r"|(?:server|request|site) returned|https? (?:error|status)"
    r"|[45]\d\d (?:not found|forbidden|unauthori[sz]ed|bad request|internal server error|service unavailable|bad gateway"
    r"|gateway time-?out|too many requests)"
    r"|(?:ssl|tls)(?:/tls)? (?:handshake|connection|certificate|error|secure channel)|ssl/tls|secure channel"
    r"|trust relationship|certificate (?:verify|verification|chain|error|is not trusted|not trusted"
    r"|has expired|expired|revoked|is invalid)"
    r"|connection (?:was |has been )?(?:closed|reset|refused|timed out|aborted)"
    r"|check (?:your )?(?:internet|network)(?: connection)?|no (?:internet|network) connection"
    r"|(?:internet|network) connection (?:is |was )?(?:unavailable|lost|down|required|not available)"
    r"|(?:you are|you're|computer is|appears to be|seems to be|currently) offline|internet access"
    r"|(?:verify|validate|activate|check) (?:your |the )?(?:licen[cs]e|product key|subscription)|online activation"
    r"|sign(?:ed|ing)?[ -]?in|(?:log(?:ged|ging)?[ -]?in|logon) (?:to|into)|log(?:[ -]?in|on) (?:failed|error|server)"
    r"|proxy (?:server|settings|configuration|authentication)|(?:license|activation) server"
    r")(?![a-z])", re.I)
# a box's message split into clauses (sentences, "Title: message", the " | " between its texts)
CLAUSE = re.compile(r"(?:[.!?;:]+|\|)(?=\s|$)|\n")
# the answers of a message box or task dialog (Wine's taskdialog is a #32770 dialog with Static and Button
# children; real Windows draws it in a DirectUIHWND, which has no captions): one of them makes a window box-shaped
# (with the German, French and Spanish answers of a message box)
_ANSWERS_L10N = (r"|abbrechen|ja|nein|wiederholen|ignorieren|schließen|weiter|annuler|oui|non|réessayer|ignorer|fermer"
                 r"|continuer|aceptar|cancelar|sí|si|reintentar|omitir|cerrar")
BOX_BUTTON = re.compile(r"^(ok|close|cancel|quit|exit|abort|retry|try again|ignore|yes|no|help|continue|copy"
                        r"|(show |hide |more )?details|report|send( report)?|don'?t send" + _ANSWERS_L10N + r")$", re.I)
# on the text path every visible button must be one of these (a wizard's Next, a launcher's Play never is)
TEXT_BOX_BUTTON = re.compile(r"^(ok|close|exit|quit|cancel|yes|no|retry|try again|abort|ignore|continue|help"
                             r"|(show |hide |more )?details" + _ANSWERS_L10N + r")$", re.I)
INPUT_CLASS = re.compile(r"edit|combobox|listbox|listview|treeview|richedit|scintilla|trackbar|updown|tabcontrol"
                         r"|toolbarwindow|rebar|msctls_statusbar|mdiclient|systreeview|syslistview|tmemo|tcombo", re.I)
BOX_CLASSES = {"#32770"}
BOX_MAX = (800, 450)  # a message box or task dialog fits in this; a main window that small is rare (expect.allow)
IGNORED_CLASSES = {"tooltips_class32", "#32768", "IME", "MSCTFIME UI", "SysShadow", "Shell_TrayWnd", "Progman",
                   "WorkerW"}
TEXT_MAX = 400
# A crash report window is never a working window, whatever its title or the app's expectation (allow): the app's
# code died and only its exception handler is up. Found in the stored compat-v1 results (2026-11-12 to 11-15):
# TreeSize 4.8.1's madExcept report (class madExceptWndClass, title "Treesizefree", scored works_with_gaps six times)
# and Paint.NET's "Paint.NET Crash" (WinForms, "... has encountered an unhandled exception and must close", ten
# times). Also winedbg's "Program Error" and the Windows/Delphi/.NET crash boxes by their own words.
CRASH_CLASSES = {"madExceptWndClass"}
CRASH_TITLE = re.compile(r"^(?:program error|(?:.{1,60} - )?application error|runtime error!?|fatal error"
                         r"|.{0,60}\bcrash(?:ed| report(?:er)?)?)$", re.I)
CRASH_TEXT = re.compile(r"unhandled exception|has stopped working|(?:encountered|caused) an? (?:unhandled|fatal)"
                        r" (?:exception|error)|\bruntime error \d+ at\b|access violation at address"
                        r"|please help us fix this bug|send(?:ing)? us the bug report", re.I)
# a title that says nothing beyond the app's name ("Blender", "Foo 2.1", "Error", "Warning"): the text of such a box
# is its message. A named window ("Tip of the Day", "Welcome", "Preferences") is judged on its title alone, so a
# tip that says "if you cannot find ..." never fails an app.
GENERIC_TITLE = re.compile(r"^[\W\d_]*(error|warning|alert|message|notice|attention|fehler|warnung|hinweis|erreur"
                           r"|avertissement|advertencia|aviso)?[\W\d_]*$", re.I)
SHORT_TEXT = 300  # a window without child controls (Qt, GTK) is read as a box only when its painted text is this short
# a document or path in a title ("error-log.txt - Notepad++", "C:\compat\missing.png"): not the app's words
DOC_NAME = re.compile(r"[\w:\\/.~-]*\.[A-Za-z][A-Za-z0-9]{0,4}\b")


def is_button(cls):
    """A button child of any toolkit: Win32 "Button", WinForms "WindowsForms10.BUTTON.app.*", Delphi "TButton",
    "TBitBtn"."""
    c = (cls or "").lower()
    return "button" in c or c in ("tbitbtn", "tspeedbutton")


def _str(v, n=TEXT_MAX * 2):
    return v[:n] if isinstance(v, str) else ""


def _size(v):
    if isinstance(v, (list, tuple)) and len(v) == 2 and all(isinstance(x, (int, float)) and not isinstance(x, bool)
                                                               for x in v):
        return [int(v[0]), int(v[1])]
    return None


def _int(v):
    return v if isinstance(v, int) and not isinstance(v, bool) else None


def norm(ev, source=None):
    """A window's evidence with every field of the type the rule reads (anything else is dropped): a malformed or
    hostile record grades as one without that evidence, never raises."""
    if not isinstance(ev, dict):
        return None
    out = {"title": _str(ev.get("title")), "class": _str(ev.get("class"), 200), "size": _size(ev.get("size")),
           "hwnd": _int(ev.get("hwnd")), "owner": _int(ev.get("owner")) or 0,
           "enabled": ev.get("enabled") if isinstance(ev.get("enabled"), bool) else None,
           "hung": ev.get("hung") is True, "text": _str(ev.get("text")), "source": source or _str(ev.get("source"), 80)}
    ctl = ev.get("controls")
    if isinstance(ctl, list):
        cs = []
        for c in ctl[:64]:
            if isinstance(c, str):
                cs.append((c, True, False))
            elif isinstance(c, dict) and isinstance(c.get("class"), str):
                cs.append((c["class"], c.get("visible") is not False, c.get("checked") is True))
        out["controls"] = cs
    if isinstance(ev.get("buttons"), list):
        out["buttons"] = [b for b in ev["buttons"][:16] if isinstance(b, str)]
    if ev.get("probe_error"):
        out["probe_error"] = _str(ev.get("probe_error"), 300) or "probe failed"
    return out


def size_of(rect):
    """[w, h] of a [left, top, right, bottom] rect, or None."""
    if not (isinstance(rect, list) and len(rect) == 4 and all(isinstance(v, (int, float)) for v in rect)):
        return None
    return [int(rect[2] - rect[0]), int(rect[3] - rect[1])]


def summary(x):
    """A window of the controller's windows list as evidence: title, class, size, hwnd, owner, enabled, hung."""
    return {"hwnd": x.get("hwnd"), "title": x.get("title") or "", "class": x.get("class") or "",
            "size": size_of(x.get("rect")), "owner": x.get("parent") or 0, "enabled": x.get("enabled", True),
            "hung": bool(x.get("hung"))}


def counted(ev):
    """A window that can be the app's last window (not a tooltip, menu, IME or zero-size window)."""
    sz = _size(ev.get("size"))
    return ev.get("class") not in IGNORED_CLASSES and not (sz and (sz[0] <= 1 or sz[1] <= 1))


def app_part(app):
    p = (app.get("check") or {}).get("window") if isinstance(app.get("check"), dict) else None
    return p if isinstance(p, str) else ""


def outside_app(title, app):
    """The title without the part that names the app (its check.window match) and without document names:
    "Blender - Unsupported Graphics Card Configuration" -> "  - Unsupported Graphics Card Configuration"."""
    pat = app_part(app)
    if pat:
        try:
            title = re.sub(pat, " ", title, count=1, flags=re.I)
        except re.error:
            pass
    return DOC_NAME.sub(" ", title)


def allowed(app, title):
    """A title the app definition expects: expect.allow or one of its dismiss steps' windows."""
    exp = app.get("expect") if isinstance(app.get("expect"), dict) else {}
    pats = [exp.get("allow")] + [st.get("window") for st in app.get("dismiss", []) if isinstance(st, dict)]
    for p in pats:
        try:
            if isinstance(p, str) and p and re.search(p, title or "", re.I):
                return True
        except re.error:
            continue
    return False


def large(ev):
    sz = ev.get("size")
    return bool(sz) and (sz[0] > BOX_MAX[0] or sz[1] > BOX_MAX[1])


def visible_controls(ev):
    return [c for c, v, _ in (ev.get("controls") or []) if v]


def shape(ev):
    """Is the (normed) window shaped like a message box? True, False, or None (unknown: an old record's title, or a
    probe whose controls call failed, which can never make a window a box)."""
    if ev.get("probe_error"):
        return False if large(ev) else None
    vis = visible_controls(ev)
    if vis:
        # a check box ("Do not show again": the helper's checked field) is not an input control
        if any(v and not k and INPUT_CLASS.search(c) and not is_button(c) for c, v, k in ev["controls"]) or len(vis) > 16:
            return False
        caps = [b.strip() for b in (ev.get("buttons") or []) if b.strip()]
        return any(BOX_BUTTON.match(b) for b in caps) and len(caps) <= 6
    if ev.get("size"):
        # no visible child windows: a toolkit that draws its own controls (Qt, GTK, SDL); its size decides
        return not large(ev)
    if ev.get("class") in BOX_CLASSES:
        return True
    return None


def failure_in(ev, app):
    """(phrase, where): the failure phrase in the title outside the app's name ("title"), else in the window's text
    ("text") when the title is generic, the probe answered, every visible button is a box answer and, for a window
    without visible child controls, the text is short; or (None, None)."""
    rest = outside_app(ev.get("title") or "", app)
    m = FAIL_PHRASE.search(rest)
    if m:
        return m.group(0), "title"
    text = ev.get("text") or ""
    if not text or ev.get("probe_error") or not GENERIC_TITLE.match(rest):
        return None, None
    caps = [b.strip() for b in (ev.get("buttons") or []) if b.strip()]
    if not all(TEXT_BOX_BUTTON.match(b) for b in caps):
        return None, None
    if not visible_controls(ev) and len(text) > SHORT_TEXT:
        return None, None
    m = FAIL_PHRASE.search(text)
    return (m.group(0), "text") if m else (None, None)


def network_in(ev, app):
    """The network phrase that makes a box about the network, or None: its title (outside the app's name) and text
    name a network act, and every clause of them that names a failure names a network act too, so a box that also
    names another failure ("Unable to initialize Direct3D 11. Please check for updates") is never the network's."""
    net = None
    for part in CLAUSE.split(outside_app(ev.get("title") or "", app) + "\n" + (ev.get("text") or "")):
        part = part.strip()
        if not part or GENERIC_TITLE.match(part):
            continue
        n = NET_PHRASE.search(part)
        if n:
            net = net or n.group(0)
        elif FAIL_PHRASE.search(part):
            return None
    return net


def box(rule, ev, found=(None, None)):
    return {"rule": rule, "title": ev.get("title") or "", "class": ev.get("class"), "size": ev.get("size"),
            "text": (ev.get("text") or "")[:TEXT_MAX] or None, "buttons": ev.get("buttons"), "phrase": found[0],
            "where": found[1], "evidence": ev.get("source") or None}


def crash_window(ev):
    """(rule, phrase) when a (normed) window is a crash report (CRASH_CLASSES, CRASH_TITLE, or CRASH_TEXT in a window
    that is not shaped like a main window), else None."""
    cls, title, text = ev.get("class") or "", (ev.get("title") or "").strip(), ev.get("text") or ""
    if cls in CRASH_CLASSES:
        return "crash_window class", cls
    m = CRASH_TITLE.search(title)
    if m:
        return "crash_window title", m.group(0)
    m = CRASH_TEXT.search(text)
    if m and (cls in BOX_CLASSES or shape(ev) is not False):
        return "crash_window text", m.group(0)
    return None


def judge(app, ev, main=True):
    """An error box record for one (normed) window's evidence, or None. main: the window graded as the app's main
    window (expect.title_not and expect.min_size apply to it alone). A crash report window comes first and is never
    allowed: its record carries crash=True (compat-v1 grades the run a crash)."""
    if ev is None:
        return None
    cw = crash_window(ev)
    if cw:
        return dict(box(cw[0], ev, (cw[1], "class" if cw[0].endswith("class") else cw[0].split()[-1])), crash=True)
    title = ev.get("title") or ""
    if allowed(app, title):
        return None
    exp = app.get("expect") if isinstance(app.get("expect"), dict) else {}
    if main and isinstance(exp.get("title_not"), str):
        try:
            if re.search(exp["title_not"], title, re.I):
                return box("expect.title_not", ev, failure_in(ev, app))
        except re.error:
            pass
    sz, ms = ev.get("size"), _size(exp.get("min_size"))
    if main and ms and sz and (sz[0] < ms[0] or sz[1] < ms[1]):
        return box("expect.min_size", ev, failure_in(ev, app))
    if shape(ev) is False:
        return None
    found = failure_in(ev, app)
    if not found[0]:
        return None
    return box("message_box" if visible_controls(ev) or ev.get("size") else "title", ev, found)


def main_evidence(r, shot_size=None):
    """The graded main window's evidence, normed: hold_main (end of the hold), else main_window (launch), else the old
    records' window_title with shot_size (the window screenshot's pixel size, a re-grade's only size evidence:
    on a Retina capture it is twice the window, which only makes a box look larger, never smaller)."""
    for k in ("hold_main", "main_window"):
        if isinstance(r.get(k), dict):
            return norm(r[k], k)
    if not isinstance(r.get("window_title"), str):
        return None
    return norm({"title": r["window_title"], "size": shot_size},
                "window_title" + (" + screenshot size" if _size(shot_size) else ""))


def grade(app, r, shot_size=None, offline=False):
    """(error_box, gap, notice) for run r, which reached its main window:
       error_box: the box that makes the run a failure, or None; box["network"] is set only for a modal box (never
                  the main window) on an offline environment whose message is about the network alone
                  (network_in): the caller grades needs_network;
       gap:       an error box that did not stop the app (non-modal, or modal over a working main window), or None;
       notice:    such a box about the network alone on an offline environment (a network_notice gap), or None."""
    if not isinstance(r, dict) or not isinstance(app, dict):
        return None, None, None
    ev = main_evidence(r, shot_size)
    if ev is None:
        return None, None, None
    eb = judge(app, ev, main=True)
    if eb:
        return eb, None, None
    # the main window painted, and its action passed or it has none: a box over it did not stop the app
    working = r.get("paint_s") is not None and r.get("action_ok") is not False
    gap = notice = None
    mh = ev.get("hwnd")
    hw = r.get("hold_windows")
    for o in (hw if isinstance(hw, list) else [])[:16]:
        o = norm(o, "hold_windows")
        if o is None or (mh is not None and o.get("hwnd") == mh) or not counted(o):
            continue
        ob = judge(app, o, main=False)
        if not ob:
            continue
        if ob.get("crash"):  # a crash report anywhere among the app's windows: the app crashed
            return ob, None, None
        modal = (mh is not None and o.get("owner") == mh) or ev.get("enabled") is False
        if modal:
            ob = dict(ob, rule="modal " + ob["rule"])
        net = network_in(o, app) if offline else None
        if modal and not working:
            return (dict(ob, network=net) if net else ob), None, None
        if net:
            notice = notice or dict(ob, network=net)
        else:
            gap = gap or ob
    return None, gap, notice


def grade_warm(app, r):
    """The error box that is the second launch's main window (warm_main_window), or None: a gap of the run (the
    first launch worked). A main window: the network rule never applies."""
    ev = norm(r.get("warm_main_window"), "warm_main_window") if isinstance(r, dict) else None
    return judge(app, ev, main=True) if ev else None


def suspicious(app, ev):
    """A window worth probing (controls, buttons, text: 2 controller calls): box-sized, dialog class, or a failure
    phrase in its title; never an allowed one, never a hung one (its calls would wait out their time limit)."""
    ev = norm(ev)
    if ev is None or ev["hung"] or allowed(app, ev.get("title")):
        return False
    return (ev.get("class") in BOX_CLASSES or (ev.get("size") is not None and not large(ev))
            or bool(FAIL_PHRASE.search(outside_app(ev.get("title") or "", app))))


def png_size(path):
    """[w, h] from a PNG's IHDR (the first 24 bytes; nothing decoded), or None."""
    try:
        with open(path, "rb") as f:
            head = f.read(24)
    except OSError:
        return None
    if len(head) < 24 or head[:8] != b"\x89PNG\r\n\x1a\n" or head[12:16] != b"IHDR":
        return None
    w, h = struct.unpack(">II", head[16:24])
    return [w, h]


def selftest(fixtures):
    """The recorded fixtures (tests/compat/fixtures/errorbox/cases.json): each case is a suite entry, a run record
    (offline: graded as an offline environment; every_arm: graded the same offline and online) and the expected rule
    (or null), gap, notice, network phrase, warm."""
    cases = json.load(open(fixtures, encoding="utf-8"))["cases"]
    for c in cases:
        for off in (False, True) if c.get("every_arm") else (c.get("offline", False),):
            eb, gap, notice = grade(c["app"], c["record"], c.get("shot_size"), off)
            wb = grade_warm(c["app"], c["record"])
            want = c["expect"]
            got = {"rule": eb["rule"] if eb else None, "gap": bool(gap), "notice": bool(notice),
                   "network": (eb or {}).get("network") or (notice or {}).get("network"), "warm": bool(wb)}
            exp = {"rule": want.get("rule"), "gap": want.get("gap", False), "notice": want.get("notice", False),
                   "network": want.get("network"), "warm": want.get("warm", False)}
            got["network"] = got["network"].lower() if got["network"] else None
            assert got == exp, (c["name"], off, got, eb, gap, notice, wb)
            if want.get("phrase"):
                assert eb and (eb["phrase"] or "").lower() == want["phrase"], (c["name"], eb)
        if c.get("offline") and want.get("network") and want.get("rule"):
            # the online arms grade the same box a failure, never needs_network
            eb = grade(c["app"], c["record"], c.get("shot_size"), False)[0]
            assert eb and eb["rule"] == want["rule"] and not eb.get("network"), (c["name"], "online", eb)
    assert png_size(__file__) is None
    assert outside_app("Blender - Unsupported Graphics Card Configuration", {"check": {"window": "Blender"}}) == \
        "  - Unsupported Graphics Card Configuration"
    assert shape(norm({"controls": ["Static", "Button"], "buttons": ["OK"]})) is True
    assert shape(norm({"controls": ["Static", "Edit", "Button"], "buttons": ["OK"]})) is False
    assert shape(norm({"controls": [{"class": "Static"}, {"class": "Edit", "visible": False}, {"class": "Button"}],
                       "buttons": ["OK"]})) is True
    assert shape(norm({"size": [1280, 720]})) is False and shape(norm({"size": [420, 160]})) is True
    assert shape(norm({})) is None and shape(norm({"size": [420, 160], "probe_error": "x"})) is None
    assert is_button("WindowsForms10.BUTTON.app.0.141b42a_r9_ad1") and is_button("TButton") and is_button("TBitBtn")
    # malformed fields: no evidence, never an exception
    for bad in ({"hold_main": {"size": "458x191", "title": 5, "controls": "x", "buttons": [1, None]}},
                {"hold_main": "x", "hold_windows": "y"}, {"window_title": ["a"]}, {"hold_windows": [None, 3, {"size": {}}]},
                {"main_window": {"title": "Foo", "size": [1, "2"], "owner": "x", "enabled": "no"}}, None, [], "s"):
        grade({"check": {"window": "Foo"}, "expect": {"min_size": "big", "title_not": 3}}, bad)
        grade({"check": "Foo", "dismiss": "x"}, bad)
        grade_warm({"check": {}}, bad)
    return len(cases)


if __name__ == "__main__":
    if sys.argv[1:2] == ["selftest"]:
        import os
        n = selftest(os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))),
                                  "tests/compat/fixtures/errorbox/cases.json"))
        print(f"errorbox selftest: ok ({n} cases)")
    else:
        sys.exit("usage: errorbox.py selftest")
