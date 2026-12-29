# Security

## Report a problem privately

Please don't open a public issue. Use one of these:

- [Report it privately on GitHub](https://github.com/vmmate/vmmate/security/advisories/new)
- Write to security@vmmate.com

Tell us the VMMate version, your macOS version, what an attacker could do, and the smallest steps that show it. Don't send a harmful program itself until we ask for it.

VMMate is made by one person with AI agents. We'll answer as soon as we can, but can't promise a time. There is no reward programme. We'll credit you in the advisory if you want that.

## Which versions get fixes

Only the newest release.

## What we most want to hear about

- a Windows program that reads or changes files outside its environment and the folders you shared
- a Windows program that reaches the internet or your local network when it shouldn't
- an AI agent that gets access the person didn't approve
- an update or compatibility list that is accepted without a valid signature
- a file that makes the app run code before the sandbox starts

## What the sandbox does and doesn't do

Windows programs run in a macOS sandbox that refuses everything it doesn't list. VMMate tests the sandbox before it starts a program and stops if a test fails. The rules and tests are in `crates/vmmate/src/policy.rs`.

No sandbox is perfect, and no outside company has audited this one. Windows programs can use anything inside their own environment and any folder you share with it. Harmful programs are still harmful.
