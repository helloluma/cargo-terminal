# Cargo

A Mac terminal built around Claude Code. Free.

## The problem

Ghostty is a great terminal. It is built for any program, though, not for Claude Code. Run several sessions and what you want is one place that shows each one and whether it is working, done, or waiting on you, plus one list of every past session, wherever it ran. Today, getting an old session back means going to the folder it ran in and picking it from that folder's list.

## Why Cargo works better with Claude Code

Cargo is built on Ghostty's engine, so the terminal itself is the same. The difference is that Cargo listens to Claude Code while it runs, so the window can tell you what is going on.

- **You see every session at a glance.** Each open tab shows its state in the sidebar: Ready, Working, Needs you, or Done. The one waiting on you is the only thing in color.
- **Every past session is one click away.** The sidebar lists every Claude Code session on your Mac, from every folder, newest first. The five you used last are in view, and Show more opens the rest by day. Search by name or folder, click one, and it resumes in the folder it started in.
- **Sessions carry names you choose.** Rename a tab or a past session. The name is saved in the same record Claude Code uses for its own, so it stays with the session.
- **Old sessions can go.** Move a past session to the Trash from its row, or press Select to check off several, or all of them, and move them together. It lands in the Mac's Trash, so it can come back.
- **It gets out of the way.** Command-B hides the sidebar and leaves only the shell.
- **Nothing of yours is changed.** Cargo hands its hooks to each session it starts. Your Claude Code settings file is never edited.

It is also a plain terminal. New shell opens your login shell, and anything that runs in a terminal runs here.

## Talk instead of typing

Press Talk in a Claude session's header and speak. Claude answers out loud and works in that same session. Press Hang up to end the call. A bar under the terminal shows the call: who is talking, the sound of both sides, and how long it has run; macOS asks once for permission to hear Claude's side, and nothing is recorded. This is Claude Code's own voice call (`/voice call`): it needs a Claude.ai sign-in, and the audio goes to Anthropic. Answer permission questions on screen. Cargo only types the command for you.

![A call: who is talking and for how long, the sound of both sides, and Hang up, in a bar under the terminal](docs/talk.png)

## Record what is said

Press Record in a session's header, or Shift-Command-R, and Cargo writes down what is said. The words show up as you say them. Press Stop and the transcript's path is typed into that same session, so Claude Code can read it. Talk through a plan, a problem or a meeting instead of typing it.

![Recording: the finished lines with their times, the words still being said under them, and the time so far beside Stop](docs/record.png)

- **It runs on your Mac.** Apple's speech engine, the one behind Voice Memos and Notes, turns the audio into text. Nothing is sent anywhere unless you turn on AssemblyAI, below.
- **It names the speakers.** When more than one voice is heard, each saved line says who: Speaker 1, Speaker 2. This also runs on your Mac; its 21 MB model downloads the first time.
- **Any mic or audio path.** The cog beside Record lists every input on the Mac, each input of an audio interface included. A meter shows what the one you pick hears, so you can test it before you record.
- **AssemblyAI, if you turn it on.** A switch under the inputs in that same menu sends the finished audio to [AssemblyAI](https://www.assemblyai.com) when you press Stop and saves its text in place of Apple's, speakers named. Once the text is on your Mac, the audio and the transcript are deleted from AssemblyAI. It is off until you turn it on, and it needs your own AssemblyAI key in the file `~/Library/Application Support/terminal-beta/assemblyai-key`.
- **Every recording is kept.** The audio and the text are saved in `~/Desktop/Recordings`. The text is written as it is heard, so closing the tab loses nothing.

## How I use it

It is the terminal I open every day to run Claude Code. It helps me do three things: keep several sessions going and see all of them in one place, see right away which one is waiting on me, and get back to any older session by searching for it instead of remembering where it ran.

## What it is built on

- **Ghostty's terminal engine.** The terminal itself is libghostty, the engine inside [Ghostty](https://ghostty.org), so text, speed and keys behave the way they do there. Cargo reads your Ghostty font and key settings if you have them.
- **GPUI**, the interface toolkit from the Zed editor, draws the window and the sidebar.
- **Apple's speech engine** (SpeechAnalyzer, new in macOS 26) for Record, with [FluidAudio](https://github.com/FluidInference/FluidAudio) to tell voices apart, and AssemblyAI's API when its switch is on. The recorder is a small Swift program, `listen`, built into the app.
- **Rust** for the rest, about 4,600 lines.
- **Claude Code's own hooks and session files.** The live state and the session list come from there.

## Install

You need a Mac with Apple silicon on macOS 26, [Claude Code](https://claude.com/claude-code), Rust, Zig 0.17, and Xcode 26 with its Metal toolchain.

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
