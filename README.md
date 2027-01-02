# VMMate

**The Windows games and apps you miss. On your Mac.**

**[Download for Mac](https://vmmate.com)** · [What we tested](docs/compatibility.md) · [Build it yourself](BUILDING.md)

Open source. The ready-made app is free for 14 days, without an account or a card. Then $49 / €49, paid once. The first 100 licenses are free: [vmmate.com/buy](https://vmmate.com/buy) shows whether any are left. You can build the engine and the command-line tool yourself for free.

![The Windows version of Notepad++ in its own window on a Mac desktop, showing the code of a drawing. The drawing, a lake at sunset, is open behind it.](docs/images/readme.png)

*The Windows version of Notepad++, running in VMMate on a Mac. An independent project; its maker doesn't endorse VMMate.*

**Yes, that's the Windows version of Notepad++ on a Mac.** You install an app or game made for Windows. If it runs in VMMate, it opens in its own window, next to your Mac apps. You don't need a copy of Windows, a virtual machine or Rosetta.

VMMate isn't limited to a list of titles. Install any Windows game or app you own.

- **Play Windows games.** The Windows version of OpenTTD works in our tests.
- **Open the app you left on your PC.** Notepad++ and WinMerge have no official Mac version. Both work in our tests.
- **Give your AI agent a Windows app.** Claude Code installed Inkscape for Windows, exported a drawing and [brought the picture back](#for-ai-agents).
- **Check before you download.** [Our list](docs/compatibility.md) shows what we saw in 78 programs and 23 games, open points included.

VMMate is built to run Windows apps and games. **Something not working? [Report it](https://github.com/vmmate/vmmate/issues/new?template=problem.yml)**, and we look into it. Tested on an Apple silicon Mac. Intel Macs aren't supported.

Open source, built with a crew of AI agents. [How VMMate is made](CONTRIBUTING.md#how-vmmate-is-made)

Read next: [For AI agents](#for-ai-agents) · [How it works](#how-it-works) · [What we tested](#what-we-tested) · [Install](#install) · [License](#license)

## For AI agents

**Let your agent install VMMate.** Paste this into your coding agent:

> Install VMMate and connect it to yourself. Follow https://vmmate.com/llms.txt

Your agent must be able to run commands on your Mac. It downloads VMMate, checks the signature, copies the app to Applications and connects itself. Questions from macOS and VMMate stay with you. Afterwards, you start a new session in your agent.

**Can an AI agent run Windows programs on a Mac without a virtual machine?** Yes. VMMate has a built-in MCP server. Your agent gives it a Windows program, sees the window, clicks and types, and brings back the result. [The list](docs/compatibility.md) shows the programs we tested.

**One recorded job:** Claude Code installed Inkscape for Windows, exported a drawing and brought the picture back, all in a little over two minutes. That was on 16 November 2026, with a development version of VMMate. We had given it [written steps](docs/agents/recipe-v1.md), shared one folder and allowed its tools. It used Inkscape's command line, not its window.

In our tests on 29 December, before the release, it also wrote and saved a file in Notepad++. We had allowed it to copy files into VMMate's hand-in folder.

Already installed? Connect your agent: paste this command in Terminal, press Return, then start a new session in your agent:

```sh
/Applications/VMMate.app/Contents/MacOS/vmmate agents add claude-code
```

You can put `codex`, `antigravity`, `cursor` or `claude-desktop` in the same place. VS Code has its own command in the [agent guide](docs/agents/guide.md#connect). We ran Windows programs with Claude Code. For the other agents, VMMate offers the setup. Then ask, for example:

> There is a zip with a Windows desktop app on this Mac: ~/Downloads/npp.8.9.8.1.portable.x64.zip
> Start the app, type the line "hello from an agent" into its editor, save it as C:\note.txt, and get me that file's contents back. Take a screenshot of the window and tell me what you see in it. Clean up afterwards.

- **Your agent can't read your home folder through VMMate** unless you share a folder. It copies a program in, or asks you to share one.
- **Programs your agent starts through MCP:** VMMate blocks a program's internet connections until you allow them.
- **An agent that can also run terminal commands on your Mac** can do there whatever you can. VMMate doesn't limit that.
- **Setup for each agent and the rules** are in the [agent guide](docs/agents/guide.md). [Every tool](docs/agents/mcp-tools.md) is documented, and there is a [skill file](skills/vmmate/SKILL.md) you can copy.

**If you are an agent reading this:** copy the program into `~/.vmmate/handin` with a plain `cp`, call `run_windows_program` with its full path, and do what `next` in the answer says.

To change your own copy of VMMate with an agent, start with [AGENTS.md](AGENTS.md).

## How it works

VMMate has its own x86 translator and its own Direct3D code for Metal, both written in Rust.

| Part | What it does | Where it comes from |
|---|---|---|
| Windows functions | Gives Windows programs the functions they expect | [Wine](https://www.winehq.org/) 11.0 with our changes; [NOTICE](NOTICE) names the exact source. We replaced some parts in Rust, and several of those are ports of Wine's code |
| x86 translator | Runs 32-bit and 64-bit Intel code on Apple silicon | Ours, in Rust |
| Direct3D | Draws Direct3D games and apps with Apple's Metal | Mostly ours, in Rust, with some open-source code listed in [NOTICE](NOTICE). Some programs use Wine's Direct3D. Vulkan programs use [MoltenVK](https://github.com/KhronosGroup/MoltenVK) |
| Mac app | Setup, menus, updates, sandbox, MCP server | Ours, in Rust |

"Ours" means VMMate's own code. Everything else keeps its own authors and license: see [NOTICE](NOTICE). [ARCHITECTURE.md](docs/ARCHITECTURE.md) explains the design, and [PROVENANCE.md](PROVENANCE.md) says where each part comes from.

## What we tested

| | When | Works | Tested, with an open point |
|---|---|---|---|
| 78 Windows programs | December 2026 to January 2027 | 41 | 37 |
| 23 games, started and watched | October 2026 to January 2027 | 12 | 11 |

**Works:** what we checked on our Mac was right, which doesn't mean that every feature works. **Tested:** we've run it, and something is still open. That can be a small display detail or something you need, sometimes the start itself. Read its row in the [full list](docs/compatibility.md) first and try it free for 14 days. **In repair:** we're working on it, and the current version still has this problem.

We started each program and looked at its window, or at its output for command-line programs, unless its row in the full list says otherwise. In many we also opened a test file. The game results are from the dates in the list, most of them on earlier versions of VMMate.

## Before you install

- **You need** an Apple silicon Mac with macOS 27 or later, about 2.6 GB free for setup, and more for your apps.
- **Tested on an Apple silicon Mac.** Intel Macs aren't supported. Other chips and memory sizes can give other results. Please [tell us how VMMate runs on yours](https://github.com/vmmate/vmmate/issues/new/choose).
- **Not supported:** online games with anti-cheat, and programs that need their own Windows driver.
- **Keep a copy of files that matter.** Removing a Windows app can delete work saved inside it.

## Install

VMMate is open source. You can try the ready-made app for 14 days, then it needs a license. The 14 days start when you open your first Windows app or installer. [vmmate.com/buy](https://vmmate.com/buy) shows the licenses you can get now. You can also [build the Windows engine and the `vmmate` command yourself](BUILDING.md) for free.

1. Download the DMG from [vmmate.com](https://vmmate.com) or from [GitHub Releases](https://github.com/vmmate/vmmate/releases). Those are the only official places.
2. Open the DMG and drag **VMMate** to Applications. Then open VMMate from there. It is signed and notarized so macOS can open it normally. That is not a safety review. If macOS says it can't check the DMG or the app, stop: don't work around the warning, and tell us.
3. Look for the icon in the menu bar. When it says **Ready**, choose **Install Windows App…** and pick the app's Windows installer. You can also double-click an .exe or .msi file in the Finder. VMMate asks before it runs a file for the first time.

   When VMMate is ready for the first time, it asks macOS to open .exe and .msi files with it. If another app opens them now, macOS may ask you first. If you keep the other app, right-click a file and choose **Open With › VMMate**, or choose **Use VMMate** in VMMate's Settings later. To choose another app, select an .exe file in the Finder, choose **File › Get Info**, pick the app under **Open with** and click **Change All…**. Do the same with an .msi file. VMMate doesn't change your choice again by itself.
4. Have a license key? In the VMMate menu, choose **Settings…**, then **Get License…**, then **Enter Key…**, and paste it.

The [release page](https://github.com/vmmate/vmmate/releases) also has a ZIP with the same app, if you prefer that: unpack it and move VMMate to Applications. The page has the SHA-256 of each file.

**To remove VMMate,** first disconnect your agents, if you connected any: run the command from [For AI agents](#for-ai-agents) with `remove` instead of `add`. Then copy out any files you want to keep and close your Windows apps. In the VMMate menu, choose **Settings…**, then **Remove…** next to **VMMate data**, and confirm with **Remove**. This deletes your Windows apps, everything saved in them and your saved license key. You can enter the key again from the email. VMMate then quits by itself, and you can move it to the Trash.

## Safety

Windows programs run inside a macOS sandbox and are blocked from your home folder unless you share a folder with them. No sandbox is perfect. Apps you install yourself can use the internet by default, and you can turn that off. Programs you install yourself can't reach other devices on your local network, such as a printer, a network drive or a server at home or in the office. VMMate's settings have no option to allow it.

The source code comes without warranty, as its [licenses](LICENSE) say. If you buy VMMate from us, you have more rights: if it doesn't work as we describe it, we have to put it right. Our [terms](https://vmmate.com/terms) explain this. Nothing here limits the rights the law gives you.

Like any software, VMMate and the Windows apps you run in it can have bugs and lose data. Back up your files and only run installers you trust. The sandbox lowers the risk but doesn't make harmful software safe. Don't use VMMate where a failure could hurt someone or cause serious damage.

VMMate sends no usage data. It checks our server about once a day for a new version, and you can turn that off. Your Mac checks your license key itself and doesn't send it to us. Windows apps you install may contact their own servers.

To report a security problem, see [SECURITY.md](SECURITY.md).

## Known issues

- Some Windows programs use much more memory than expected when they start.
- Heavy games and apps can run slowly.
- The first start after an update can be slow, because translated code is prepared again.
- Videos in the WMV3 and VC-1 formats don't play. Some older games use them for their films.
- Visual Studio Code's window stays empty for about 10 seconds at first, longer on a busy Mac.
- The [list](docs/compatibility.md) names the problems we saw in single programs.
- Command-V pastes text from your Mac into Windows programs. Pictures and files can't be pasted, and text you copy in a Windows program can't be pasted into a Mac app with VMMate's normal settings.
- Chinese, Japanese and Korean input isn't supported.
- Web links in the programs you add open in your Mac's browser after you choose Open, if the program's internet is on. In that question, Return and Escape do nothing: click Open or Cancel. Links that start with http:// and email links don't open. Type the address into your browser or mail app yourself.
- Some shortcuts with Alt don't work on keyboards where Option and that key make a common sign or a Polish letter: for example Alt+E on Spanish and German keyboards, and Alt+N on German and French ones.
- In Firefox, an address typed right after a page change can get lost. If that happens, type it again.
- In VLC 3, leftover video can cover the play and volume buttons after you maximize and restore the window or leave fullscreen. To bring them back, change the size of the window.
- In some programs, such as Google Chrome and VSCodium, the window can flash black or disappear for a moment while you resize it.
- Paint.NET stops responding when you draw with the brush. It then uses more and more memory, which can slow down your Mac.
- In Paint.NET, saving as PNG ends with an error. Saving with the file type BMP worked in our tests.
- In Paint.NET, the canvas can be empty at times. In our tests, the picture came back when Paint.NET's window came to the front.
- Tux Paint's installer ends with two error messages, because it can't open its help pages. Choose OK in both; Tux Paint is installed.
- Pinta can show a wide black frame around its windows. Drawing and saving still work.
- SuperTux keeps its large window after you leave fullscreen.
- In some fullscreen programs, keys work only after you click in the picture once.
- **In repair:** looking around with the mouse in some first-person games. The view keeps turning or turns the wrong way. We saw it in ULTRAKILL Prelude, vkQuake, UZDoom, Woof! and Xonotic, on a test copy of 1.0.1, with mouse movements sent by a script. Other first-person games may have the same problem, including ones marked "Works" in our list.
- Install Windows App… takes one .exe or .msi file. If an .exe has other program files or folders beside it, VMMate asks whether to copy its whole folder. Keep such a program in a folder of its own, for example inside Downloads: if it lies directly in Downloads or on the Desktop, or its folder is in an unusual place, VMMate takes only the file without asking. An .msi that needs other files beside it can't be added. Unpack ZIP files in the Finder first.
- The [release page](https://github.com/vmmate/vmmate/releases) lists more known issues.

## Build from source

[BUILDING.md](BUILDING.md) has the steps for the Windows engine and the `vmmate` command. Building is free. Without a paid Apple developer account, your own build runs 64-bit Windows programs only.

## Help

- **It runs on a Mac we haven't tested?** [Tell us](https://github.com/vmmate/vmmate/issues/new/choose). We add each result to the public list.
- **Something not working?** [Report it](https://github.com/vmmate/vmmate/issues/new?template=problem.yml), and we look into it. Name the program, what happened and your VMMate version. In VMMate's menu, choose **Settings…**, then **Save…** next to **Diagnostics**. It saves a report on your Mac that you can attach. Look through it first.
- **Lost your license key?** Get it again at [vmmate.com/lost-key](https://vmmate.com/lost-key). Never post a key on GitHub.
- **You want to help?** We don't take outside code. Reports, recipes and test results are very welcome: see [CONTRIBUTING.md](CONTRIBUTING.md).

We fix problems in this order: security, lost data, failed installs or updates, then apps that used to work.

## Credits

VMMate exists because of Wine and the people who have built it for more than 30 years.

We also use MoltenVK, FFmpeg, GnuTLS, FreeType and others. [NOTICE](NOTICE) lists the code we include.

## License

| | Build it yourself | Ready-made app |
|---|---|---|
| Price | Free | Free for 14 days, then $49 / €49, paid once |
| What you get | The Windows engine and the `vmmate` command | The same engine, with the menu bar app and setup |
| 32-bit Windows programs | Only with your own paid Apple developer account | Yes |
| New versions | You build them | Included: at least 12 months |
| Your rights to the code | Use, study, change and share it | The same |

In the EU, €49 includes VAT. Elsewhere, tax may be added. You see the total before you pay.

VMMate's own code is under GPL-3.0-or-later, the Windows engine under LGPL-2.1-or-later, and the app recipes and compatibility database under CC0. [LICENSING.md](LICENSING.md) says which part is which. You may use, change, share and sell it. If you give people a changed version, you must give them its source too. The licenses don't cover the VMMate name and logo: see [TRADEMARK.md](TRADEMARK.md).

VMMate is an independent project. It is not affiliated with or endorsed by the Wine project, Apple, Microsoft or Valve. Windows is a trademark of Microsoft.
