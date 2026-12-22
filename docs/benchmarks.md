# Benchmarking Avix

How to measure whether Avix's boost makes a difference on your PC, in a way other people can trust.
Results are welcome as a [benchmark report](https://github.com/Avilash2001/avix/issues/new?template=benchmark_report.yml),
including results that show no difference.

## What to expect

The boost helps most when **other programs compete with the game** for CPU time, disk or memory:
CPUs with 4–6 threads, 8 GB of RAM, a browser and Discord open, Windows Update downloading. On a
fast PC with nothing running in the background, expect little or no difference. That's a valid
result too.

This guide measures the **boost only** (power plan, priorities, paused update services, memory).
Debloat tweaks are permanent changes and are measured separately: apply or revert them before you
start, and keep them the same for every run.

## Synthetic results: where the boost matters, and where it doesn't

Measured on 2026-12-22 with Avix 0.1.9 on a Ryzen 7 5700X (8 cores / 16 threads), RTX 3060, 16 GB,
Windows 11 26H2. The "game" is [`examples/demo_game.rs`](../examples/demo_game.rs) in `--bench` mode
(uncapped, about 4 ms of CPU work per frame), the background load is the same program in
`--load N` mode (N threads at 100 %). Each figure is the mean of two 14-second runs after a
5-second warm-up; the spread between identical runs was about ±3 % on the average and more on the
lows, so read small gaps as "no difference". A synthetic test says how the *mechanisms* behave. It
is not a prediction for a real game.

**Plenty of spare cores: nothing to win.** One game thread, 16 logical processors:

| Busy background threads | Avix off | Avix 0.1.9 defaults | Old defaults (throttle everything, High priority) |
|---|---|---|---|
| 0 | 221 FPS, 1 % low 185 | 221, 188 | 221, 185 |
| 4 | 212, 187 | 216, 180 | 220, 181 |
| 12 | 212, 184 | 216, 180 | 211, 179 |

**More busy threads than the CPU has: keeping background apps off the game's cores helps.**

| Game | Busy background threads | Avix off | 0.1.9 defaults | Throttling only, no background cores | Old defaults |
|---|---|---|---|---|---|
| one thread | 24 | 192 FPS, 1 % low 173 | 198, 166 | 166, 138 | 176, 152 |
| one thread | 40 | 191, 169 | 205, 164 | 166, 136 | 175, 152 |
| job system, 6 workers | 24 | 126, 118 | 140, 121 | 125, 117 | not run |

In a second pass of the one-thread / 24-thread case the unboosted run also had an 82 ms freeze
(1 % low 146) that the boosted runs didn't (1 % low 183). Note the fourth column: lowering the
background apps' priority *without* moving them off the game's cores made things worse than doing
nothing, and so did the old defaults. That's why background cores are on by default where the CPU
has six cores or more.

**A small CPU that's oversubscribed: the difference between unplayable and fine.** The same
job-system game (3 workers) and the load both pinned to 4 cores / 8 threads, to stand in for a
4-core PC, where background cores don't apply:

| Busy background threads | Avix off | Throttle busy apps (0.1.9 default on 4 cores) | Game untouched (anti-cheat), throttle busy apps |
|---|---|---|---|
| 0 | 142 FPS, 1 % low 123 | 142, 123 | not run |
| 3 | 144, 122 | 140, 121 | not run |
| 8 | **30, 1 % low 15** | **136, 127** | **136, 128** |

The engine itself used 0.00–0.14 % CPU and 2.8–3.3 MB of RAM during these runs (about 5 MB with
frame-time measurement on).

**Is the built-in measurement right?** The stand-in game counts its own frames. Over a 75-second
run it reported 222.6 FPS average and a 1 % low of 189.6; Avix, reading Windows' graphics events
from outside, reported 222.3 and 188.1.

## The quick way: Avix's own numbers

Since v0.1.9 Avix measures the boosted app itself (**Dashboard → This session** while it runs,
**Recent sessions** afterwards): average FPS, 1% low and hitches, read from the same Windows graphics
events CapFrameX uses. Games played while Avix is **paused** (tray → Pause) are measured too, with
nothing changed. For a rough answer, play the same thing twice for ten minutes or more, once paused
and once on: **Recent sessions** then shows the two side by side for that game.

It's a rough answer because a normal match is never the same twice. For numbers other people can
trust, use a repeatable scene and CapFrameX, as below.

## What you need

- [CapFrameX](https://www.capframex.com) (free, open source; it uses Intel's PresentMon to record
  every frame).
- A game with a **built-in benchmark** (most repeatable: e.g. Shadow of the Tomb Raider,
  Cyberpunk 2077, F1, Forza Horizon, Total War), or a fixed route you can repeat closely (CS2
  workshop benchmark maps, the VALORANT Range).
- About 45 minutes.

## Steps

1. **Prepare the same conditions for every run.** Restart the PC, open your usual background apps
   and leave them open for the whole test. A realistic set: a browser with a few tabs and a 1080p
   YouTube video playing, Discord, the game's launcher. Write down exactly what was open.
2. **Fix the game's settings**: resolution, preset, V-Sync **off**, frame cap **off** (a cap hides
   differences).
3. **Set CapFrameX** to capture 60 seconds (Capture tab → capture time) and pick a hotkey.
4. **Alternate six runs**: Avix **paused** (tray → Pause), Avix **on** (tray → Auto-boost; check
   the tray icon turns green when the game starts), paused, on, paused, on. Alternating cancels out
   the PC warming up over time. Start the capture at the same moment of the benchmark each time.
5. **Read the results** in CapFrameX's Analysis tab: **Average FPS**, **1% low** and **0.1% low**
   for each run. Use the Comparison tab for a chart of a paused run against an on run.
6. **Report the median** of the three runs for each mode, plus the lowest and highest. If the
   difference between modes is smaller than the spread between runs of the same mode, call it
   "no measurable difference".

## Results template

```
PC:          CPU / GPU / RAM (size, speed, sticks) / drive the game is on
Windows:     11 24H2 (from winver)
Avix:        0.1.x
Game:        name, settings preset, resolution, scene (built-in benchmark / route)
Background:  what was open

| Avix   | Run | Average FPS | 1% low | 0.1% low |
|--------|-----|-------------|--------|----------|
| paused | 1   |             |        |          |
| on     | 1   |             |        |          |
| paused | 2   |             |        |          |
| on     | 2   |             |        |          |
| paused | 3   |             |        |          |
| on     | 3   |             |        |          |

Median, paused:  avg ___  1% ___  0.1% ___
Median, on:      avg ___  1% ___  0.1% ___
```

Attach the CapFrameX comparison chart if you can.
