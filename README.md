# BTY

**Your local LLM shouldn't die at 3 AM. BTY makes sure it doesn't.**

Rust-powered process watchdog. Zero dependencies. ~250KB binary.

```bash
bty ollama serve
bty python -u worker.py
bty --heartbeat-file alive.txt --timeout 15 python -u inference.py
```

No config files. No services. No setup. Just prepend `bty` and go to sleep.

## The Problem

You start Ollama, kick off an overnight inference job, go to sleep. You wake up and discover the process died at 2:47 AM. Your GPU sat idle for 6 hours. Your batch job needs to start over.

This happens constantly with local AI workloads. Ollama freezes. Python scripts hit OOM and crash. LM Studio hangs silently. Nobody is watching.

BTY watches.

## What it does

BTY wraps any process, monitors it, and respawns it when it dies or hangs.

**Near-instant death detection** — OS-level process polling. Your process dies, BTY knows within a second.

**Hang detection** — optional heartbeat file mode catches stuck processes. A frozen Ollama that's still "alive" but not responding? If your process stops updating the heartbeat file, BTY assumes it's hung, kills it, and respawns.

**Full tree cleanup** — Windows Job Objects prevent orphan processes under normal operation. When BTY kills a stuck process, it kills the entire process tree. No zombie Python workers eating your VRAM.

**Exponential backoff** — respawn delays double each time (1s → 2s → 4s → 8s → 16s cap). Won't hammer your system if the process keeps crashing. Resets to 1s after 60 seconds of stability.

**Self-healing guarantee** — if BTY itself crashes, the OS automatically kills the child process tree via `KILL_ON_JOB_CLOSE`. Prevents orphan processes under normal operation.

**Zero dependencies** — pure Rust stdlib. No tokio, no serde, no bloat. Single binary, ~250KB.

## How it works

BTY is a loop:

1. Start your process
2. Check if it's alive (or responsive)
3. If not, kill and restart
4. Repeat forever

```
┌─────────┐         ┌──────────────┐
│   BTY   │ spawns  │ Your Process │
│ (Rust)  │────────>│  (anything)  │
│         │         │              │
│  Job    │ locked  │   PID 1234   │
│ Object  │◄───────>│   + children │
└────┬────┘         └──────┬───────┘
     │                     │
     │  polls every 1s     │
     │  (is it alive?)     │
     │                     │
     │  [optional]         │
     │  checks heartbeat   │
     │  file freshness     │
     │                     │
     ▼                     ▼
Process dies?         File stale?
──> respawn           ──> kill + respawn
```

**Job Object guarantee**: The child process is locked in a Windows Job Object with `KILL_ON_JOB_CLOSE`. If BTY crashes, the OS automatically kills the entire child process tree. Verified in testing: Ctrl+C on BTY correctly terminates all child processes.

## Install

Build from source:

```bash
git clone https://github.com/gustavobiiel/BTY
cd BTY
cargo build --release
```

Binary at `target/release/bty.exe` (~250KB).

## Usage

### Quick start (PID Poll Mode)

Just prepend `bty` to your command. Works with anything, zero config.

```bash
# Keep Ollama alive overnight (most common use case)
bty ollama serve

# Keep your inference script running
bty python -u my_model.py

# Keep LM Studio's backend alive
bty --no-window lms server start

# Limit to 5 restarts
bty --max-respawns 5 python -u batch_job.py
```

PID poll mode detects process death within a second. If your process crashes, BTY respawns it. Simple.

**Limitation:** PID poll cannot detect hangs (process alive but stuck). For that, use heartbeat mode.

### Heartbeat File Mode (catches hangs)

Your process writes to a file periodically. If the file goes stale, BTY kills and respawns. This catches silent hangs — the kind where your Ollama is "running" but hasn't generated a token in 5 minutes.

```bash
# Kill if alive.txt isn't updated for 30 seconds
bty --heartbeat-file alive.txt --timeout 30 python -u worker.py
```

Your process just needs to touch the file:

```python
# Python: add this to your main loop
import pathlib, time

while True:
    result = run_inference()
    pathlib.Path("alive.txt").write_text(str(time.time()))
```

```javascript
// Node: touch file every 5 seconds
const fs = require('fs');
setInterval(() => fs.writeFileSync('alive.txt', Date.now().toString()), 5000);
```

**Heartbeat limitations:** This mode relies on filesystem timestamps (`metadata.modified()`). It may be unreliable on network drives or filesystems with low timestamp resolution (FAT32). For most local setups (NTFS, ext4), it works well. The heartbeat interval of your process should be significantly shorter than `--timeout` to avoid false positives.

### Options

| Flag | Default | Description |
|------|---------|-------------|
| `--heartbeat-file <PATH>` | none | File to monitor for freshness |
| `--timeout <SECS>` | 10 | Kill after N seconds of stale heartbeat |
| `--check-interval <MS>` | 1000 | Health check frequency |
| `--max-backoff <SECS>` | 16 | Maximum respawn delay |
| `--stability <SECS>` | 60 | Uptime to reset backoff to 1s |
| `--max-respawns <N>` | 0 (infinite) | Stop after N respawns |
| `--no-window` | off | Hide child process window (Windows) |

### Ctrl+C behavior

BTY does not override Ctrl+C handling. When you press Ctrl+C, the signal is propagated to the child process. The child can handle it (e.g. Python raises `KeyboardInterrupt`). BTY exits and the Job Object ensures all child processes are terminated. This results in clean shutdown for most CLI-based workloads.

## Why not systemd / pm2 / supervisord?

BTY is not trying to replace them. Different tools for different jobs.

**systemd** is excellent for Linux servers. But if you're on Windows running Ollama, systemd doesn't exist for you. And even on Linux, configuring a systemd unit for a quick Python script is overkill.

**pm2** is designed for Node.js applications. It works, but it's 50MB+ of Node dependencies for something that should be a single binary.

**supervisord** requires Python, config files, and setup. Great for production servers. Overkill for "I just want my local LLM to not die."

BTY is designed for local AI workloads: single binary, zero config, zero dependencies, handles both crashes **and** silent hangs, guarantees full process tree cleanup on Windows via Job Objects. If you're running production servers, use systemd. If you're running local AI and want it to just stay alive, BTY is purpose-built for that.

## Known Limitations (v0.1)

- **Windows only.** Linux support is planned for v0.2. macOS for v0.3.
- **No graceful shutdown.** When BTY kills a process (timeout or hang detected), it terminates immediately via Job Object. The child process does not get a chance to save state or close connections. If your process writes to a database, ensure it uses WAL mode or similar crash-safe mechanisms. Graceful shutdown (`--graceful-timeout`) is planned for v0.2.
- **Heartbeat depends on filesystem timestamps.** See heartbeat limitations above. Network drives and FAT32 may cause issues.
- **No structured logs yet.** BTY outputs human-readable logs to stderr. JSON structured logging (`--log-json`) is planned for v0.2.

## Platform Support

| Platform | Status |
|----------|--------|
| Windows 10/11 | Stable (v0.1) |
| Linux | Planned (v0.2) |
| macOS | Planned (v0.3) |

## Origin

BTY was built by Gustavo Gabriel / BTY Technology as a standalone process watchdog for local AI resilience. The name stands for **Build Trust Yield** — build reliable systems, trust they'll keep running, yield results while you sleep.

## Contributing

Found a bug? Process not respawning correctly? Open an issue. PRs welcome.

## License

MIT — Gustavo Gabriel / BTY Technology, 2026
