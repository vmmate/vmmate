; vmmate compat probe for AutoHotkey v2 (tests/compat/apps.json "autohotkey").
; Exercises what AHK users rely on: a Gui window, SendInput into a focused control,
; a keyboard-hook hotkey ($ forces the low-level hook) fired by the script's own
; level-1 SendEvent, and a RegisterHotKey hotkey. The results end up in the window
; title, which the suite matches: "AHK probe send=yes hook=yes reg=yes".
#Requires AutoHotkey v2.0
#SingleInstance Force
InstallKeybdHook

res := Map("send", "no", "hook", "no", "reg", "no")

$F9:: {
    global res
    res["hook"] := "yes"
}

#UseHook false
^!F10:: {
    global res
    res["reg"] := "yes"
}

g := Gui(, "vmmate AHK probe")
e := g.Add("Edit", "w320")
g.Show("w360 h80")
WinActivate("vmmate AHK probe")
WinWaitActive("vmmate AHK probe", , 5)
e.Focus()
SendInput("vmmate-ahk-ok")
Sleep(400)
res["send"] := (e.Value = "vmmate-ahk-ok") ? "yes" : "no"
SendLevel(1)
SendEvent("{F9}")
Sleep(400)
SendLevel(0)
SendEvent("^!{F10}")
Sleep(400)
g.Title := "AHK probe send=" res["send"] " hook=" res["hook"] " reg=" res["reg"]
FileAppend("send=" res["send"] " hook=" res["hook"] " reg=" res["reg"] "`n", "*")
