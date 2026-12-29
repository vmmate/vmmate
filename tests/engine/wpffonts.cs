// WPF font fixture: what WPF's text stack does with the system
// fonts. For each family a WPF app commonly asks for, the GlyphTypeface WPF picks (the step that
// threw UriFormatException on `\??\unix\...` font paths), its font file URI and the width of a
// sample string; then every family of Fonts.SystemFontFamilies. Built in the environment by Wine
// Mono's csc (scripts/wpf-fonts-probe.py); output: one line per family, then "summary ok=N fail=M".
using System;
using System.Globalization;
using System.IO;
using System.Linq;
using System.Windows;
using System.Windows.Media;

static class WpfFonts
{
    static string Probe(string family)
    {
        try
        {
            var tf = new Typeface(new FontFamily(family), FontStyles.Normal, FontWeights.Normal, FontStretches.Normal);
            GlyphTypeface g;
            if (!tf.TryGetGlyphTypeface(out g))
                return "none";
            var text = new FormattedText("The quick brown fox 0123", CultureInfo.InvariantCulture,
                FlowDirection.LeftToRight, tf, 16.0, Brushes.Black);
            var uri = g.FontUri == null ? "-" : g.FontUri.ToString();
            return string.Format(CultureInfo.InvariantCulture, "ok uri={0} width={1:F2} family={2}", uri,
                text.Width, string.Join("|", g.FamilyNames.Values.ToArray()));
        }
        catch (Exception e)
        {
            return "FAIL " + e.GetType().Name + ": " + e.Message.Replace("\n", " ");
        }
    }

    [STAThread]
    static int Main(string[] args)
    {
        var outPath = args.Length > 0 ? args[0] : "wpffonts.txt";
        int ok = 0, fail = 0;
        using (var w = new StreamWriter(outPath))
        {
            string[] core = { "Segoe UI", "Tahoma", "Arial", "Times New Roman", "Courier New", "Calibri",
                              "Cambria", "Consolas", "Microsoft Sans Serif", "Marlett", "Symbol", "Wingdings",
                              "Global User Interface" };
            foreach (var f in core)
            {
                var r = Probe(f);
                if (r.StartsWith("FAIL")) fail++; else ok++;
                w.WriteLine("core " + f + ": " + r);
            }
            int n = 0;
            try
            {
                foreach (var ff in Fonts.SystemFontFamilies)
                {
                    n++;
                    var r = Probe(ff.Source);
                    if (r.StartsWith("FAIL")) fail++; else ok++;
                    w.WriteLine("system " + ff.Source + ": " + r);
                }
            }
            catch (Exception e)
            {
                fail++;
                w.WriteLine("system enumeration FAIL " + e.GetType().Name + ": " + e.Message);
            }
            w.WriteLine("system families " + n);
            w.WriteLine("summary ok=" + ok + " fail=" + fail);
        }
        return fail == 0 ? 0 : 1;
    }
}
