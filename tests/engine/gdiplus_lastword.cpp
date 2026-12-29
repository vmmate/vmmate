// Reproduces OBS Studio's GDI+ text source losing the last word under Wine:
// OBS appends '\n', measures text.size()+1 (with NUL) at PointF(0,0), trims the
// extra newline line from the bitmap, and draws text.size() chars into the raw
// measured RectF. Wine's gdip_format_string gives '\n' a non-zero advance, so
// the last word wraps below the bitmap.
// Build: {x86_64,i686}-w64-mingw32-g++ -std=c++17 -O2 -municode -static
//        gdiplus_lastword.cpp -o gdiplus_lastword.exe -lgdiplus -lgdi32
// Call sequence follows OBS Studio plugins/obs-text/gdiplus/obs-text.cpp (GPL-2.0-or-later).

#include <windows.h>
#include <objidl.h>
#include <gdiplus.h>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cwchar>
#include <string>
#include <vector>

using namespace Gdiplus;

#if defined(__x86_64__) || defined(_M_X64)
static const char *kArch = "x64";
#else
static const char *kArch = "i386";
#endif

static const float kEps = 1e-4f;
static const LONG kMinSize = 2, kMaxSize = 16384;
static const int64_t kMaxArea = 4096LL * 4096LL;

struct ScopedDC { HDC h = nullptr; ~ScopedDC() { if (h) DeleteDC(h); } };
struct ScopedFont { HFONT h = nullptr; ~ScopedFont() { if (h) DeleteObject(h); } };
struct Metrics { uint64_t ink = 0; int right_col = -1; };
struct RunState { int setup_errors = 0, group_total[5] = {}, group_cut[5] = {}; };

struct CaseSpec {
	char group = 'A';
	const wchar_t *face = L"Arial", *raw_text = L"The Blue Marble", *box_text = nullptr;
	int size = 56, slack_k = 0, slack_widen = 0, extents_extra = 0, extents_h = 400;
	bool bold = false, append_nl = true, outline = false, slack_mode = false, extents = false;
	StringTrimming trimming = StringTrimmingWord;
	INT extra_flags = 0;
	StringAlignment align = StringAlignmentNear;
	std::string opt;
};

static bool chk(RunState &st, const char *call, Status s) {
	if (s != Ok) { std::printf("ERR %s status=%d\n", call, (int)s); st.setup_errors++; return false; }
	return true;
}

static bool chk_w32(RunState &st, const char *call, bool ok) {
	if (!ok) { std::printf("ERR %s gle=%lu\n", call, (unsigned long)GetLastError()); st.setup_errors++; return false; }
	return true;
}

static std::string esc(const wchar_t *s) {
	std::string out;
	for (; *s; ++s) {
		unsigned int c = (unsigned int)*s;
		if (c == '\n') out += "\\n";
		else if (c == '\r') out += "\\r";
		else if (c == '\\') out += "\\\\";
		else if (c == '"') out += "\\\"";
		else if (c >= 0x20 && c <= 0x7e) out.push_back((char)c);
		else { char b[16]; std::snprintf(b, sizeof(b), "\\u%04x", c & 0xffffu); out += b; }
	}
	return out;
}

static LONG f2sz(float v) {
	if (!std::isfinite(v) || v <= 0.0f) return 0;
	return v >= (float)kMaxSize ? kMaxSize : (LONG)v;
}

static SIZE clamp_bmp(LONG cx, LONG cy) {
	if (cx < kMinSize) cx = kMinSize;
	if (cy < kMinSize) cy = kMinSize;
	cx += cx % 2;
	cy += cy % 2;
	if (cx > kMaxSize) cx = kMaxSize;
	if (cy > kMaxSize) cy = kMaxSize;
	if ((int64_t)cx * (int64_t)cy > kMaxArea) {
		if (cx > cy) cx = (LONG)(kMaxArea / cy);
		else cy = (LONG)(kMaxArea / cx);
		cx = (cx & ~1L) < kMinSize ? kMinSize : (cx & ~1L);
		cy = (cy & ~1L) < kMinSize ? kMinSize : (cy & ~1L);
	}
	return SIZE{cx, cy};
}

static bool make_font(RunState &st, HDC hdc, const wchar_t *face, int size, bool bold,
                      ScopedFont &hf, int &nl_w, std::wstring &chosen) {
	LOGFONTW lf = {};
	lf.lfHeight = size;
	lf.lfWeight = bold ? FW_BOLD : FW_DONTCARE;
	lf.lfQuality = ANTIALIASED_QUALITY;
	lf.lfCharSet = DEFAULT_CHARSET;
	std::wcsncpy(lf.lfFaceName, face, LF_FACESIZE - 1);
	hf.h = CreateFontIndirectW(&lf);
	if (!chk_w32(st, "CreateFontIndirectW", hf.h != nullptr)) return false;
	HGDIOBJ old = SelectObject(hdc, hf.h);
	if (!chk_w32(st, "SelectObject", old != nullptr && old != HGDI_ERROR)) return false;
	SIZE sz = {};
	wchar_t buf[LF_FACESIZE] = {};
	bool ok1 = chk_w32(st, "GetTextExtentPoint32W", GetTextExtentPoint32W(hdc, L"\n", 1, &sz) != 0);
	bool ok2 = chk_w32(st, "GetTextFaceW", GetTextFaceW(hdc, LF_FACESIZE, buf) > 0);
	SelectObject(hdc, old);
	if (!ok1 || !ok2) return false;
	nl_w = (int)sz.cx;
	chosen = buf;
	return true;
}

static bool remove_nl_padding(RunState &st, Graphics &g, Font &font, const StringFormat &fmt, RectF &box) {
	RectF before, after;
	if (!chk(st, "MeasureString(W)", g.MeasureString(L"W", 2, &font, PointF(0, 0), &fmt, &before))) return false;
	if (!chk(st, "MeasureString(W\\n)", g.MeasureString(L"W\n", 3, &font, PointF(0, 0), &fmt, &after))) return false;
	float ocx = after.Width - before.Width, ocy = after.Height - before.Height;
	if (ocx >= 1.0f) ocx -= 1.0f;
	box.Width -= ocx;
	box.Height -= ocy;
	return true;
}

static bool render_once(RunState &st, Font &font, const StringFormat &fmt, const std::wstring &text,
                        INT draw_len, SIZE bmp_sz, const RectF &box, bool outline, Metrics &out) {
	bmp_sz = clamp_bmp(bmp_sz.cx, bmp_sz.cy);
	std::vector<uint8_t> bits((size_t)bmp_sz.cx * (size_t)bmp_sz.cy * 4, 0);
	{
		Bitmap bmp(bmp_sz.cx, bmp_sz.cy, 4 * bmp_sz.cx, PixelFormat32bppARGB, bits.data());
		if (!chk(st, "Bitmap", bmp.GetLastStatus())) return false;
		Graphics gb(&bmp);
		if (!chk(st, "Graphics(Bitmap)", gb.GetLastStatus())) return false;
		SolidBrush brush(Color(255, 255, 255, 255));
		if (!chk(st, "SolidBrush", brush.GetLastStatus())) return false;
		if (!chk(st, "Clear", gb.Clear(Color(0, 0, 0, 0)))) return false;
		if (!chk(st, "SetCompositingMode", gb.SetCompositingMode(CompositingModeSourceOver))) return false;
		if (!chk(st, "SetTextRenderingHint", gb.SetTextRenderingHint(TextRenderingHintAntiAlias))) return false;
		if (!chk(st, "SetSmoothingMode", gb.SetSmoothingMode(SmoothingModeAntiAlias))) return false;
		if (outline) {
			FontFamily fam;
			if (!chk(st, "Font::GetFamily", font.GetFamily(&fam)) || !chk(st, "FontFamily", fam.GetLastStatus())) return false;
			INT style = font.GetStyle();
			if (!chk(st, "Font::GetStyle", font.GetLastStatus())) return false;
			REAL em = font.GetSize();
			if (!chk(st, "Font::GetSize", font.GetLastStatus())) return false;
			GraphicsPath path;
			if (!chk(st, "GraphicsPath", path.GetLastStatus())) return false;
			if (!chk(st, "GraphicsPath::AddString", path.AddString(text.c_str(), draw_len, &fam, style, em, box, &fmt))) return false;
			if (!chk(st, "Graphics::FillPath", gb.FillPath(&brush, &path))) return false;
		} else if (!chk(st, "Graphics::DrawString", gb.DrawString(text.c_str(), draw_len, &font, box, &fmt, &brush))) {
			return false;
		}
		gb.Flush(FlushIntentionSync);
		if (!chk(st, "Graphics::Flush", gb.GetLastStatus())) return false;
	}
	uint64_t ink = 0;
	int right_col = -1;
	for (LONG y = 0; y < bmp_sz.cy; ++y) {
		const uint8_t *row = bits.data() + (size_t)y * (size_t)bmp_sz.cx * 4;
		for (LONG x = 0; x < bmp_sz.cx; ++x) {
			uint8_t a = row[x * 4 + 3];
			if (a) { ink += a; if ((int)x > right_col) right_col = (int)x; }
		}
	}
	out = Metrics{ink, right_col};
	return true;
}

static bool run_case(RunState &st, const CaseSpec &c, bool *out_cut = nullptr) {
	ScopedDC dc{CreateCompatibleDC(nullptr)};
	if (!chk_w32(st, "CreateCompatibleDC", dc.h != nullptr)) return false;
	ScopedFont hf;
	int nl_w = 0;
	std::wstring chosen;
	if (!make_font(st, dc.h, c.face, c.size, c.bold, hf, nl_w, chosen)) return false;

	Graphics mg(dc.h);
	if (!chk(st, "Graphics(HDC)", mg.GetLastStatus())) return false;
	Font font(dc.h, hf.h);
	if (!chk(st, "Font(HDC,HFONT)", font.GetLastStatus())) return false;
	StringFormat fmt(StringFormat::GenericTypographic());
	if (!chk(st, "StringFormat", fmt.GetLastStatus())) return false;
	INT flags = StringFormatFlagsNoFitBlackBox | c.extra_flags | (c.extents ? 0 : StringFormatFlagsMeasureTrailingSpaces);
	if (!chk(st, "SetFormatFlags", fmt.SetFormatFlags(flags)) ||
	    !chk(st, "SetTrimming", fmt.SetTrimming(c.trimming)) ||
	    !chk(st, "SetAlignment", fmt.SetAlignment(c.align)) ||
	    !chk(st, "SetLineAlignment", fmt.SetLineAlignment(StringAlignmentNear)))
		return false;

	std::wstring text = c.raw_text;
	if (c.append_nl) text.push_back(L'\n');
	INT meas_len = c.append_nl ? (INT)text.size() + 1 : (INT)text.size(), draw_len = (INT)text.size();

	RectF box, raw_box, got_box, ref_box;
	SIZE got_bmp = {}, ref_bmp = {};
	INT lines = 0;
	std::string opt = c.opt;
	LONG widen = 4 * c.size;

	if (c.extents) {
		RectF unwrapped;
		if (!chk(st, "MeasureString(unwrapped)", mg.MeasureString(text.c_str(), meas_len, &font, PointF(0, 0), &fmt, &unwrapped)))
			return false;
		LONG ext_cx = f2sz(std::ceil(unwrapped.Width)) + c.extents_extra, ext_cy = c.extents_h;
		RectF layout(0.0f, 0.0f, (float)ext_cx, (float)ext_cy);
		if (!chk(st, "MeasureString(extents)", mg.MeasureString(text.c_str(), meas_len, &font, layout, &fmt, &box, nullptr, &lines)))
			return false;
		raw_box = box;
		got_bmp = clamp_bmp(ext_cx, ext_cy);
		got_box = RectF(0.0f, 0.0f, raw_box.Width, raw_box.Height);
		ref_bmp = clamp_bmp(got_bmp.cx + widen, got_bmp.cy);
		ref_box = RectF(0.0f, 0.0f, raw_box.Width + (float)widen, raw_box.Height);
		char b[48];
		std::snprintf(b, sizeof(b), "extents=%ldx%ld(+%d)", (long)ext_cx, (long)ext_cy, c.extents_extra);
		opt = b;
	} else {
		if (!chk(st, "MeasureString", mg.MeasureString(text.c_str(), meas_len, &font, PointF(0, 0), &fmt, &box)))
			return false;
		raw_box = box;
		box.X = box.Y = 0.0f;
		if (c.append_nl && !remove_nl_padding(st, mg, font, fmt, box)) return false;
		SIZE obs_bmp = clamp_bmp(f2sz(box.Width + kEps), box.Height < (float)c.size ? (LONG)c.size : f2sz(box.Height + kEps));
		if (c.slack_mode) {
			LONG sw = c.slack_widen > widen ? c.slack_widen : widen;
			LONG base_cx = f2sz(std::ceil(raw_box.Width));
			if (obs_bmp.cx > base_cx) base_cx = obs_bmp.cx;
			got_bmp = ref_bmp = clamp_bmp(base_cx + sw, obs_bmp.cy);
			got_box = RectF(0.0f, 0.0f, raw_box.Width + (float)c.slack_k, raw_box.Height);
			ref_box = RectF(0.0f, 0.0f, raw_box.Width + (float)sw, raw_box.Height);
		} else {
			got_bmp = obs_bmp;
			got_box = RectF(0.0f, 0.0f, raw_box.Width, raw_box.Height);
			ref_bmp = clamp_bmp(got_bmp.cx + widen, got_bmp.cy);
			ref_box = RectF(0.0f, 0.0f, raw_box.Width + (float)widen, raw_box.Height);
		}
		if (c.box_text) {
			RectF narrow;
			if (!chk(st, "MeasureString(box_text)", mg.MeasureString(c.box_text, -1, &font, PointF(0, 0), &fmt, &narrow)))
				return false;
			got_box.Width = narrow.Width;
		}
		RectF probe;
		if (!chk(st, "MeasureString(lines)", mg.MeasureString(text.c_str(), draw_len, &font, got_box, &fmt, &probe, nullptr, &lines)))
			return false;
	}
	if (!std::isfinite(raw_box.Width) || !std::isfinite(raw_box.Height)) {
		std::printf("ERR MeasureString non-finite\n"); st.setup_errors++; return false;
	}

	Metrics got_m, ref_m;
	if (!render_once(st, font, fmt, text, draw_len, got_bmp, got_box, c.outline, got_m) ||
	    !render_once(st, font, fmt, text, draw_len, ref_bmp, ref_box, c.outline, ref_m))
		return false;

	double kept = (ref_m.ink > 0) ? (100.0 * (double)got_m.ink / (double)ref_m.ink) : 0.0;
	int cut_px = ref_m.right_col - got_m.right_col;
	// outline letters may sit up to a pixel elsewhere, which changes the ink; a lost word moves the right edge
	bool is_cut = (c.outline ? cut_px > c.size / 4 || kept < 80.0 : kept < 98.0) || (c.extents && lines > 2);
	int gi = c.group - 'A';
	if (gi >= 0 && gi < 5) { st.group_total[gi]++; if (is_cut) st.group_cut[gi]++; }
	if (out_cut) *out_cut = is_cut;

	std::printf("%c %s face=\"%s\" size=%d bold=%d text=\"%s\" opt=%s meas_w=%.1f nl_w=%d kept=%.1f right_got=%d right_ref=%d cut_px=%d lines=%d gdi_face=\"%s\"\n",
	            c.group, is_cut ? "CUT" : "OK", esc(c.face).c_str(), c.size, c.bold ? 1 : 0,
	            esc(text.c_str()).c_str(), opt.c_str(), (double)raw_box.Width, nl_w, kept,
	            got_m.right_col, ref_m.right_col, cut_px, (int)lines, esc(chosen.c_str()).c_str());
	return true;
}

static void run_all(RunState &st) {
	const wchar_t *faces[] = {L"Arial", L"Tahoma", L"Verdana", L"Times New Roman", L"Courier New", L"Segoe UI"};
	const int sizes[] = {16, 56, 130, 256};
	for (const wchar_t *face : faces)
		for (int sz : sizes)
			for (int b = 0; b <= 1; ++b) {
				CaseSpec c; c.group = 'A'; c.face = face; c.size = sz; c.bold = (b != 0); c.opt = "trim=Word";
				run_case(st, c);
			}

	const struct { StringTrimming t; const char *opt; } trims[] = {
		{StringTrimmingNone, "trim=None"}, {StringTrimmingCharacter, "trim=Character"},
		{StringTrimmingWord, "trim=Word"}, {StringTrimmingEllipsisCharacter, "trim=EllipsisCharacter"},
		{StringTrimmingEllipsisWord, "trim=EllipsisWord"}, {StringTrimmingEllipsisPath, "trim=EllipsisPath"},
	};
	for (const auto &ti : trims) { CaseSpec c; c.group = 'B'; c.trimming = ti.t; c.opt = ti.opt; run_case(st, c); }
	{ CaseSpec c; c.group = 'B'; c.extra_flags = StringFormatFlagsNoWrap; c.opt = "flags=+NoWrap"; run_case(st, c); }
	{ CaseSpec c; c.group = 'B'; c.extra_flags = StringFormatFlagsLineLimit; c.opt = "flags=+LineLimit"; run_case(st, c); }
	{ CaseSpec c; c.group = 'B'; c.align = StringAlignmentCenter; c.opt = "align=Center"; run_case(st, c); }
	{ CaseSpec c; c.group = 'B'; c.align = StringAlignmentFar; c.opt = "align=Far"; run_case(st, c); }
	for (int sz : {20, 24, 49, 56, 72, 96, 128, 130, 200})
		for (const wchar_t *face : {L"Arial", L"Tahoma", L"Segoe UI"})
			for (int b = 0; b <= 1; ++b) {
				CaseSpec c; c.group = 'B'; c.outline = true; c.face = face; c.size = sz; c.bold = (b != 0); c.opt = "outline";
				run_case(st, c);
			}

	const struct { const wchar_t *txt; bool nl; const char *opt; } texts[] = {
		{L"Marble", true, "one_word"}, {L"The Blue Marble  ", true, "trailing_spaces"},
		{L"Tonight: how Apollo 17 took this photo", true, "long_line"},
		{L"The Blue Marble\nas seen from Apollo", true, "multi_lf_top"},
		{L"as seen from Apollo\nThe Blue Marble", true, "multi_lf_bot"},
		{L"The Blue Marble\r\nas seen from Apollo", true, "multi_crlf"},
		{L"I\n\nI", true, "blank_lf"}, {L"I\r\n\r\nI", true, "blank_crlf"},
		{L"The Blue Marble", false, "no_append_nl"},
	};
	for (const auto &ti : texts) { CaseSpec c; c.group = 'C'; c.raw_text = ti.txt; c.append_nl = ti.nl; c.opt = ti.opt; run_case(st, c); }
	// a blank line in a box narrower than the newline itself
	{ CaseSpec c; c.group = 'C'; c.raw_text = L"I\n\nI"; c.box_text = L"I"; c.opt = "blank_lf_narrow"; run_case(st, c); }
	{ CaseSpec c; c.group = 'C'; c.raw_text = L"I\r\n\r\nI"; c.box_text = L"I"; c.opt = "blank_crlf_narrow"; run_case(st, c); }
	// NoWrap: a space that does not fit, then a newline
	{ CaseSpec c; c.group = 'C'; c.raw_text = L"The Blue Marble \nas seen"; c.box_text = L"The Blue Marble"; c.extra_flags = StringFormatFlagsNoWrap; c.opt = "nowrap_space_lf"; run_case(st, c); }

	int d_nl = 0;
	{
		ScopedDC dc{CreateCompatibleDC(nullptr)};
		ScopedFont hf;
		std::wstring dummy;
		if (chk_w32(st, "CreateCompatibleDC(D)", dc.h != nullptr))
			make_font(st, dc.h, L"Arial", 56, false, hf, d_nl, dummy);
	}
	const int ks[5] = {0, d_nl / 2, d_nl > 0 ? d_nl - 1 : 0, d_nl, d_nl + 1};
	const char *kl[5] = {"0", "nl/2", "nl-1", "nl", "nl+1"};
	bool saw_cut = false;
	int stop_k = -1;
	for (int i = 0; i < 5; ++i) {
		CaseSpec c; c.group = 'D'; c.slack_mode = true; c.slack_k = ks[i]; c.slack_widen = d_nl + 2;
		char b[32]; std::snprintf(b, sizeof(b), "k=%d(%s)", ks[i], kl[i]); c.opt = b;
		bool cut = false;
		if (run_case(st, c, &cut)) { if (cut) saw_cut = true; else if (saw_cut && stop_k < 0) stop_k = ks[i]; }
	}
	if (!saw_cut) std::printf("D_STOP nl_w=%d cut_stops_at_k=none(no_cut)\n", d_nl);
	else if (stop_k >= 0) std::printf("D_STOP nl_w=%d cut_stops_at_k=%d\n", d_nl, stop_k);
	else std::printf("D_STOP nl_w=%d cut_stops_at_k=none(still_cut)\n", d_nl);

	{ CaseSpec c; c.group = 'E'; c.extents = true; c.extents_extra = 0; run_case(st, c); }
	{ CaseSpec c; c.group = 'E'; c.extents = true; c.extents_extra = 200; run_case(st, c); }

	int total_cut = 0, total_all = 0;
	for (int i = 0; i < 5; ++i) {
		std::printf("SUMMARY %c cut=%d of %d\n", 'A' + i, st.group_cut[i], st.group_total[i]);
		total_cut += st.group_cut[i];
		total_all += st.group_total[i];
	}
	std::printf("RESULT cut=%d of %d arch=%s\n", total_cut, total_all, kArch);
}

int wmain() {
	RunState st;
	GdiplusStartupInput in;
	ULONG_PTR token = 0;
	if (!chk(st, "GdiplusStartup", GdiplusStartup(&token, &in, nullptr))) return 2;
	run_all(st);
	GdiplusShutdown(token);
	if (st.setup_errors > 0) return 2;
	int total_cut = 0;
	for (int i = 0; i < 5; ++i) total_cut += st.group_cut[i];
	return total_cut > 0 ? 1 : 0;
}
