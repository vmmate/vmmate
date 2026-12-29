@echo off
for %%I in ("C:\Program Files") do echo pf %%~sI
for %%I in ("C:\Program Files (x86)") do echo pf86 %%~sI
for %%I in ("C:\Program Files\Common Files") do echo common %%~sI
for %%I in ("C:\Program Files (x86)\Common Files") do echo common86 %%~sI
if exist C:\PROGRA~1\nul (echo progra1 resolves) else (echo progra1 none)
if exist C:\prog~fbu\nul (echo lower-case-short resolves) else (echo lower-case-short none)
