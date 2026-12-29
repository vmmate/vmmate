# How VMMate works

A Windows program is Intel machine code that calls Windows functions and often draws with Direct3D. An Apple silicon Mac has none of these. VMMate supplies all three, and keeps the program in a sandbox.

```mermaid
flowchart TB
  P[A person] --> A[Menu bar app]
  G[An AI agent] -->|MCP| C[Controller]
  A --> C
  C -->|starts and watches| S
  subgraph S[macOS sandbox, one per environment]
    W[Windows program] --> X[x86 translator]
    W --> WI[Wine, with our changes]
    W --> D[Direct3D front end]
    D -->|command ring| E[Metal executor]
  end
  E --> V[Presenter: the window on your Mac]
  C --> N[Network broker]
  S -.->|only if allowed| N
```

## What happens when you open a program

1. The app or an agent asks the **controller** (`crates/vmmate`) to start a program. The controller is one Rust program that serves the app, the command line and MCP.
2. The controller picks the program's **environment**: a private folder with its own Windows files and registry. Environments are copy-on-write clones of a prepared base (`clonefile`), so a new one takes little time and space.
3. It writes a sandbox profile for that environment and checks that the sandbox really refuses what it should. If a check fails, nothing starts.
4. Wine's loader starts inside the sandbox and maps the Windows program.
5. The first Intel instruction goes to the translator. It turns blocks of Intel code into ARM code and keeps the result on disk for the next start.
6. The program calls Windows functions. Most run as native ARM code, so only the program's own code is translated.
7. When it draws, the picture goes to the **presenter** (`crates/vmmate-present`), a normal Mac program outside the sandbox that owns the window and sends back mouse and keyboard input.

## The x86 translator

`crates/vmmate-x86` decodes, interprets and compiles 32-bit and 64-bit Intel code. It writes ARM instructions directly and doesn't use LLVM or Cranelift.

- **An interpreter** covers every instruction we support. It is slow, simple, and the reference the compiler is tested against.
- **The first compiler** translates blocks, and whole functions where it can find them. Intel registers stay in fixed ARM registers.
- **The second compiler** takes hot loops and functions and removes work the first one had to keep.

Four problems make this hard:

- **Memory order.** Intel chips promise a stricter order between threads than ARM chips. Apple's chips have a mode for the Intel order, and macOS gives it only to programs signed with a special permission. Without it, the translator uses ARM's ordered loads and stores.
- **Flags.** Almost every Intel instruction sets status flags, and few are read. The translator remembers how to compute them and does it only when needed.
- **Old floating point.** x87 calculates with 80 bits and ARM has no such type. Common cases use 64-bit hardware with checks. The rest is done exactly in software.
- **Code that changes.** Programs load, patch and generate code. The translator write-protects pages it has translated and notices when one changes (`src/jit/smc.rs`).

A crash must look right too. Windows programs catch their own faults and inspect the registers. `src/jit/fault.rs` rebuilds the exact Intel state from the middle of translated ARM code.

### How we test it

We compare the compilers with the interpreter on fixed, random and recorded programs. Then we test the tests: `scripts/mutation-demo.sh` damages the compiler's output one instruction at a time and counts how many damages the tests notice.

## Graphics

`crates/vmmate-d3d` replaces the Direct3D DLLs that Windows programs load. It doesn't draw. It writes compact commands into a ring in shared memory (`crates/vmmate-gpucmd`), and `crates/vmmate-gpu` reads them on another thread and calls Metal. The program can go on while the Mac draws.

Shaders arrive as DXBC or DXIL, Microsoft's compiled formats. `crates/vmmate-dxbc` and `crates/vmmate-dxil` translate them to Metal's shading language, and some compute shaders directly to Metal's compiled format (`crates/vmmate-air`).

Not everything goes this way. Vulkan uses MoltenVK, OpenGL uses Wine's front end with Apple's OpenGL, and Wine's own Direct3D is a fallback for some programs.

## The Windows side

The engine is Wine 11.0 with the patches in `engine/patches*`; [NOTICE](../NOTICE) names the exact source. It is built for ARM: the system DLLs are ARM code that Intel programs can call (Microsoft's ARM64EC format), and 32-bit programs go through WoW64, as on Windows.

We move parts of Wine to Rust step by step:

- **Inside a Wine module**, as a library linked into it, such as system calls and memory in `crates/vmmate-nt` and `crates/vmmate-ntmem`.
- **In front of a Wine DLL.** Our DLL answers the functions it knows and passes the rest to Wine's, which stays beside it. A switch turns ours off, so you can find out which one has a bug.
- **As a separate process.** `crates/vmmate-server` holds the registry next to Wine's own server, and programs talk to it through shared memory.

Every crate says in its `Cargo.toml` whether it ports Wine code. Ports keep Wine's license and credits.

## The sandbox

`crates/vmmate/src/policy.rs` writes the profile. It starts from "refuse everything" and adds what is needed:

- **Files:** the program's own environment, and read access to the engine and parts of macOS. Your home folder is refused except for folders you share.
- **Network:** direct connections are refused. A broker outside the sandbox makes them, if the environment is allowed to use the internet. It refuses your local network unless you allow that too.
- **Devices:** microphone, camera and raw disks are refused.

For environments that an AI agent makes, internet access is off by default. An agent connected through MCP can't turn it on without a person's yes.

## Other parts

- **Compatibility data** (`crates/vmmate-compatdb`, `apps/`): what we tested, and settings some programs need. A setting is a named switch, not free text, so the data can't run commands.
- **Updates** (`crates/vmmate-update`): an update must carry a valid signature from our key and from Apple before it replaces the app.
- **License** (`crates/vmmate-key`): checks the license key and the 14-day trial on the Mac, without the internet. It is on in our official release and off in copies you build yourself.

## Five places worth reading

1. `crates/vmmate-x86/src/jit/fault.rs`: from an ARM signal back to an exact Intel state.
2. `crates/vmmate-x86/src/jit/smc.rs`: noticing changed code when a memory page is larger on the Mac than on Windows.
3. `crates/vmmate-gpucmd/src/ring.rs`: a small ring between two threads, laid out for Apple's cache lines.
4. `engine/patches/0046-server-ntdll-native-registry-server.patch`: taking the registry out of Wine's server without breaking the rest.
5. `crates/vmmate/src/policy.rs`: the sandbox profile, and the forbidden things we try, and must be refused, before a program may start.
