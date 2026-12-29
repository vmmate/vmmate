# win-oracle-run.ps1: runs the real-Windows oracle set on a hosted Windows runner. Called by
# .github/workflows/win-oracle.yml after scripts/win-oracle-build.sh made the binaries on Linux; never run by hand.
#   pwsh scripts/win-oracle-run.ps1 -Bin <dir> -Out <dir> -Label <x64|arm64> -Sets <e1,clean,probes|all> [-Repeats 3]
#     [-Budget <seconds>]
# -Budget is this runner's time for the spec probes, counted from the script's start (0: none). A probe starts only if
# its time limit fits the time left; otherwise its record says "incomplete: out of time", so the workflow's Run step
# never cuts a probe mid-record or leaves later probes with no record.
# <Bin>/<arch>/ (x86_64, i686, and aarch64 on an Arm64 runner) holds our probes (dfz_*.exe, d3d9oracle, d3d9msaa, d3d9caps, fontmetrics) and Wine's conformance
# tests (<module>_test.exe, LGPL), <Bin>/cases/ the diff-fuzz regression cases. Everything goes to <Out>/<Label>/:
# env.txt (Windows build, CPU, display adapter, system DLL versions), and per arch and repeat one file per
# probe or test unit, each ending with an "exit <code> <seconds>" line ("timeout" when the time limit ended it).
param([string]$Bin, [string]$Out, [string]$Label, [string]$Sets = "all", [int]$Repeats = 3, [int]$GdiCases = 400, [int]$Budget = 0)
$ErrorActionPreference = "Continue"
$started = Get-Date
$dst = Join-Path $Out $Label
New-Item -ItemType Directory -Force -Path $dst | Out-Null
$want = @{}
foreach ($s in $Sets.Split(",")) { $want[$s.Trim()] = $true }
function Want($s) { return $want.ContainsKey("all") -or $want.ContainsKey($s) }

# no crash dialogs (Windows Error Reporting): a crashing probe ends at once and its log shows the last case
$wer = "HKCU:\Software\Microsoft\Windows\Windows Error Reporting"
New-Item -Force -Path $wer | Out-Null
Set-ItemProperty -Path $wer -Name DontShowUI -Value 1 -Type DWord
Set-ItemProperty -Path $wer -Name Disabled -Value 1 -Type DWord

$os = Get-CimInstance Win32_OperatingSystem
$cv = Get-ItemProperty "HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion"
$envl = @()
$envl += "label $Label"
$envl += "os $($os.Caption) | version $($os.Version) | build $($cv.CurrentBuild).$($cv.UBR) | display $($cv.DisplayVersion) | arch $($os.OSArchitecture)"
$envl += "cpu $((Get-CimInstance Win32_Processor | Select-Object -First 1).Name) | cores $([Environment]::ProcessorCount) | ram_gb $([math]::Round($os.TotalVisibleMemorySize / 1MB, 1))"
foreach ($v in Get-CimInstance Win32_VideoController) {
    $envl += "video $($v.Name) | driver $($v.DriverVersion) | pnp $($v.PNPDeviceID) | mode $($v.CurrentHorizontalResolution)x$($v.CurrentVerticalResolution)"
}
$envl += "session $((Get-Process -Id $PID).SessionId) | user $env:USERNAME | interactive $([Environment]::UserInteractive)"
foreach ($d in "bcrypt", "gdi32", "gdi32full", "win32u", "windowscodecs", "xinput1_4", "xinput9_1_0", "xinput1_3", "msvcrt", "d3d9", "ucrtbase") {
    foreach ($dir in "System32", "SysWOW64") {
        $p = "C:\Windows\$dir\$d.dll"
        if (Test-Path $p) { $envl += "dll $dir\$d.dll $((Get-Item $p).VersionInfo.FileVersion)" } else { $envl += "dll $dir\$d.dll absent" }
    }
}
$envl | Set-Content -Path (Join-Path $dst "env.txt")
$envl | ForEach-Object { Write-Output $_ }

function Run-Timed([string]$exe, [string[]]$argv, [string]$log, [int]$limit, [string]$cwd) {
    $t0 = Get-Date
    $sp = @{ FilePath = $exe; WorkingDirectory = $cwd; RedirectStandardOutput = $log; RedirectStandardError = "$log.err"; PassThru = $true; NoNewWindow = $true }
    if ($argv.Count -gt 0) { $sp.ArgumentList = $argv }
    $p = Start-Process @sp
    $null = $p.Handle
    $code = "timeout"
    if ($p.WaitForExit($limit * 1000)) { $p.WaitForExit(); $code = $p.ExitCode } else { try { $p.Kill($true) } catch {} ; $p.WaitForExit(5000) | Out-Null }
    $secs = [math]::Round(((Get-Date) - $t0).TotalSeconds, 1)
    if ((Test-Path $log) -and (Get-Item $log).Length -gt 0) {
        try {
            $fs = [IO.File]::OpenRead($log); $null = $fs.Seek(-1, "End"); $last = $fs.ReadByte(); $fs.Close()
            if ($last -ne 10) { Add-Content -Path $log -Value "" }
        } catch {}
    }
    if (Test-Path "$log.err") { Get-Content "$log.err" | Add-Content $log; Remove-Item "$log.err" }
    Add-Content $log "exit $code $secs"
    Write-Host ("{0,-48} exit {1} {2}s" -f (Split-Path $log -Leaf), $code, $secs)
    return $code
}

# A diff-fuzz probe run that survives a crashing case: the case whose "B i" line has no "C i" line is recorded as
# "X i crash <exit>" and the probe starts again after it (the replay's remaining cases, or the rest of the gen range).
function Run-Dfz([string]$exe, [string]$cases, [int]$gcount, [string]$log, [string]$work) {
    $lines = @()
    if ($cases) { $lines = @(Get-Content $cases | Where-Object { $_ -and -not $_.StartsWith("#") }) }
    $pos = 0
    $start = 0
    Set-Content -Path $log -Value "probe $(Split-Path $exe -Leaf)"
    for ($try = 1; $try -le 200; $try++) {
        $part = Join-Path $work "part.txt"
        if ($cases) {
            $rest = Join-Path $work "rest.cases"
            $lines[$pos..($lines.Count - 1)] | Set-Content -Path $rest
            $argv = @("replay", $rest, "v")
        } else {
            $argv = @("gen", "1", "$start", "$($gcount - $start)", "v")
        }
        $code = Run-Timed $exe $argv $part 300 $work
        $text = @(Get-Content $part)
        $text | Add-Content $log
        if ($text -contains "done") { break }
        $open = $null
        foreach ($l in $text) { if ($l -match '^B (\d+)$') { $open = [int64]$Matches[1] } elseif ($l -match '^C (\d+) ') { $open = $null } }
        if ($null -eq $open) { break }
        Add-Content $log "X $open crash $code"
        if ($cases) {
            $k = $pos
            while ($k -lt $lines.Count -and -not $lines[$k].StartsWith("$open ")) { $k++ }
            $pos = $k + 1
            if ($pos -ge $lines.Count) { break }
        } else {
            $start = [int]$open + 1
            if ($start -ge $gcount) { break }
        }
    }
    Remove-Item -ErrorAction SilentlyContinue (Join-Path $work "part.txt"), (Join-Path $work "rest.cases")
}

# The spec probes (sets=probes; never part of "all"): <Bin>/probes.txt from win-oracle-build.sh names each probe,
# the subject that answers it (WIN, WARP or WIN+WARP) and its source. Each record starts with a header that says so,
# the Windows build, the d3d9.dll, ddraw.dll and d3d10warp.dll versions the probe's architecture loads and whether
# the record is complete; the header ends at the first "# end header" line, and everything after it is the probe's
# own output (stdout, then stderr) and the "exit <code> <seconds>" line.
$probes = @()
$plist = Join-Path $Bin "probes.txt"
if ($want.ContainsKey("probes") -and (Test-Path $plist)) { $probes = @(Get-Content $plist) }
$skipped = @{}
$onrunner = @{}
foreach ($l in $probes) {
    $f = $l -split " "
    if ($f[0] -eq "skipped") { $skipped["$($f[1]) $($f[2])"] = $f[3] }
    if ($f[0] -eq "runner") { $onrunner[$f[2]] = $f[1] }
}
$build = "$($cv.CurrentBuild).$($cv.UBR)"
$video = (Get-CimInstance Win32_VideoController | ForEach-Object { $_.Name }) -join ", "
function Dll-Version([string]$dir, [string]$d) {
    $p = "C:\Windows\$dir\$d"
    if (Test-Path $p) { return "$dir\$d $((Get-Item $p).VersionInfo.FileVersion)" }
    return "$dir\$d absent"
}
function Probe-Header([string[]]$f, [string]$arch) {
    $dir = if ($arch -eq "i686") { "SysWOW64" } else { "System32" }
    $h = @("# win-oracle probe record (scripts/win-oracle-run.ps1)")
    $h += "# probe $($f[1]) | source docs/specs/probes/$($f[5]) | sha256 $($f[6]) | commit $($f[7])"
    $h += switch ($f[2]) {
        "WARP" { "# answered-by WARP: Direct3D device answers; this hosted runner has no GPU, so the device is Microsoft's software driver WARP (Basic Render Driver, d3d10warp.dll), not a GPU driver" }
        "WIN+WARP" { "# answered-by WIN+WARP: runtime and ddraw.dll answers; device calls on this runner are answered by the software driver WARP (no GPU)" }
        default { "# answered-by WIN: Windows' Direct3D 9 runtime (d3d9.dll) and ddraw.dll answer; no call goes to a device driver" }
    }
    $h += "# runner $Label | arch $arch | windows $($os.Caption) build $build ($($cv.DisplayVersion)) | display adapter $video"
    $h += "# $(Dll-Version $dir 'd3d9.dll') | $(Dll-Version $dir 'ddraw.dll') | $(Dll-Version $dir 'd3d10warp.dll')"
    return $h
}

$cases = Join-Path $Bin "cases"
$arches = @("x86_64", "i686")
if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { $arches += "aarch64" }
foreach ($arch in $arches) {
    $b = Join-Path $Bin $arch
    if (-not (Test-Path $b)) { continue }
    $o = Join-Path $dst $arch
    New-Item -ItemType Directory -Force -Path $o | Out-Null
    $work = Join-Path $env:RUNNER_TEMP "wo1-$arch"
    New-Item -ItemType Directory -Force -Path $work | Out-Null
    if (Want "e1") {
        for ($r = 1; $r -le $Repeats; $r++) {
            foreach ($t in "bcrypt", "xinput", "wic") {
                $c = Join-Path $cases "$t.cases"
                if (Test-Path $c) { Run-Dfz (Join-Path $b "dfz_$t.exe") $c 0 (Join-Path $o "dfz_$t.r$r.txt") $work }
            }
            Run-Dfz (Join-Path $b "dfz_gdi.exe") "" $GdiCases (Join-Path $o "dfz_gdi.r$r.txt") $work
        }
        foreach ($m in "bcrypt", "xinput1_3", "gdi32", "windowscodecs", "msvcrt") {
            $exe = Join-Path $b "$($m)_test.exe"
            if (-not (Test-Path $exe)) { continue }
            $names = (& $exe --list 2>$null | Select-Object -Skip 1) -split "\s+" | Where-Object { $_ }
            foreach ($n in $names) { Run-Timed $exe @($n) (Join-Path $o "wt_$($m)_$n.txt") 120 $work | Out-Null }
        }
    }
    if (Want "clean") {
        Run-Timed (Join-Path $b "d3d9oracle.exe") @("all") (Join-Path $o "d3d9oracle.txt") 180 $work | Out-Null
        Run-Timed (Join-Path $b "d3d9msaa.exe") @() (Join-Path $o "d3d9msaa.txt") 120 $work | Out-Null
        Run-Timed (Join-Path $b "d3d9caps.exe") @() (Join-Path $o "d3d9caps.txt") 120 $work | Out-Null
        Run-Timed (Join-Path $b "fontmetrics.exe") @() (Join-Path $o "fontmetrics.txt") 180 $work | Out-Null
    }
    if ($probes.Count -gt 0 -and $arch -ne "aarch64") {
        $po = Join-Path $o "probes"
        New-Item -ItemType Directory -Force -Path $po | Out-Null
        foreach ($l in $probes) {
            $f = $l -split " "
            $log = Join-Path $po "$(Split-Path $f[1] -Leaf).txt"
            if ($f[0] -eq "missing") {
                $name = [IO.Path]::GetFileNameWithoutExtension($f[1])
                Set-Content -Path (Join-Path $po "$name.txt") -Value @("# win-oracle probe record", "# probe $name | source docs/specs/probes/$($f[1])", "# complete NO: not built, the source is not in the probes checkout", "# end header")
                continue
            }
            if ($f[0] -ne "probe") { continue }
            $hdr = Probe-Header $f $arch
            $exe = Join-Path (Join-Path $b "probes") "$($f[1]).exe"
            if ($onrunner.ContainsKey($f[5]) -and $onrunner[$f[5]] -ne $Label) {
                Set-Content -Path $log -Value ($hdr + "# complete not-run: runner=$($onrunner[$f[5]]) in the manifest; this runner is ${Label}" + "# end header")
                continue
            }
            if ($skipped.ContainsKey("$arch $($f[5])")) {
                Set-Content -Path $log -Value ($hdr + "# complete not-run: only=$($skipped["$arch $($f[5])"]) in the manifest; this record's architecture is ${arch}" + "# end header")
                continue
            }
            if (-not (Test-Path $exe)) {
                Set-Content -Path $log -Value ($hdr + "# complete NO: not built for $arch (see probes.txt)" + "# end header")
                continue
            }
            if ($Budget -gt 0) {
                $left = [math]::Max(0, [int][math]::Floor($Budget - ((Get-Date) - $started).TotalSeconds))
                if ($left -lt [int]$f[3]) {
                    Set-Content -Path $log -Value ($hdr + "# complete NO: incomplete: out of time, not run (the probe's limit is $($f[3]) s; $left s were left of this runner's $Budget s budget)" + "# end header")
                    Write-Host ("{0,-48} out of time ({1}s left, limit {2}s)" -f (Split-Path $log -Leaf), $left, $f[3])
                    continue
                }
            }
            $code = Run-Timed $exe @() "$log.body" ([int]$f[3]) $work
            $body = @(Get-Content "$log.body")
            $mark = "# $($f[1]) done"
            $said = @($body | Select-Object -SkipLast 1 | Where-Object { $_.Trim() })
            $last = if ($said.Count) { $said[-1] } else { "" }
            if ($f[4] -eq "yes") {
                if ($last -eq $mark -and "$code" -eq "0") { $hdr += "# complete yes: the last line is '$mark', exit 0" }
                else { $hdr += "# complete NO: INCOMPLETE RECORD (the last line is not '$mark'; exit $code)" }
            } else {
                $hdr += "# complete unknown: the probe prints no done line; exit $code"
            }
            $hdr += "# end header"
            Set-Content -Path $log -Value $hdr
            $body | Add-Content $log
            Remove-Item "$log.body"
        }
    }
}
Write-Output "WIN-ORACLE RUN DONE $Label"
