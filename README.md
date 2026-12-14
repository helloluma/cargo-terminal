# Cargo

A Mac terminal built around Claude Code. Free.

![Cargo with a Claude Code session waiting for an answer](docs/cargo.png)

## Why it works better with Claude Code

A normal terminal shows Claude Code as text in a tab and knows nothing else about it. Cargo listens to Claude Code while it runs, so the window itself can tell you what is going on.

- **You see every session at a glance.** Each open tab shows its state in the sidebar: Ready, Working, Needs you, or Done. The one waiting on you is the only thing in color.
- **Every past session is one click away.** The sidebar lists every Claude Code session on your Mac, from every folder, newest first. Search by name or folder, click one, and it resumes in the folder it started in.
- **Sessions carry names you choose.** Rename a tab or a past session. The name is saved in the same record Claude Code uses for its own, so it stays with the session.
- **Old sessions can go.** Move a past session to the Trash from its row. It lands in the Mac's Trash, so it can come back.
- **It gets out of the way.** Command-B hides the sidebar and leaves only the shell.
- **Nothing of yours is changed.** Cargo hands its hooks to each session it starts. Your Claude Code settings file is never edited.

It is also a plain terminal. New shell opens your login shell, and anything that runs in a terminal runs here.

## How I use it

It is the terminal I open every day to run Claude Code. I start a few sessions, go do something else, and the sidebar tells me which one is waiting on me. To get back to older work I search the past sessions and reopen one.

## What it is built on

- **Ghostty's terminal engine.** The terminal itself is libghostty, the engine inside [Ghostty](https://ghostty.org), so text, speed and keys behave the way they do there. Cargo reads your Ghostty font and key settings if you have them.
- **GPUI**, the interface toolkit from the Zed editor, draws the window and the sidebar.
- **Rust** for the rest, about 2,000 lines.
- **Claude Code's own hooks and session files.** The live state and the session list come from there.

## Install

You need a Mac with Apple silicon, [Claude Code](https://claude.com/claude-code), Rust, Zig 0.17, and Xcode with its Metal toolchain.

```sh
git clone https://github.com/helloluma/cargo-terminal
cd cargo-terminal
./install.command
```

That builds Cargo and puts it in Applications. Run it again to update.

## Status

Early. Built and used on macOS 26 with Claude Code 2.1. It has not been tried on a Mac without Ghostty installed.

Cargo is also the name of Rust's build tool. Inside the code this project is called `terminal-beta`, so the two never meet.

## License

MIT. See [LICENSE](LICENSE).
