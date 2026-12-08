# Hush

Real-time microphone noise suppression and meeting notes for Windows. It lives
in the system tray, strips background noise out of your microphone and goes
completely silent between sentences, so the people you talk to hear your voice
and little else. It can also record your meetings, write them out as text and
summarise them, all on your own computer.

Hush used to be called *Mic Noise Cancel*. See
[Coming from Mic Noise Cancel?](#coming-from-mic-noise-cancel) if you're
updating.

The interface is available in **English and Swedish**.

---

## Read this first

Windows doesn't let an ordinary program create a new microphone. That takes a
signed kernel driver. The standard way around it, which commercial tools use
too, is a **virtual audio cable**:

```
   Microphone  ──►  Hush  ──►  CABLE Input
                                    │
                          (the cable, inside Windows)
                                    │
                                    ▼
          Teams / Zoom / Discord ◄── CABLE Output
```

1. Install **VB-CABLE** (free) from <https://vb-audio.com/Cable/>. Download it,
   unzip it, right-click `VBCABLE_Setup_x64.exe` → *Run as administrator*,
   click *Install Driver* and restart the computer.
2. Start this app. It finds the cable on its own.
3. In Teams, Zoom, Discord or OBS, choose **CABLE Output** as the microphone.

The names are from the cable's point of view: the app writes *into* the cable
and the meeting app reads *out of* it. Never pick CABLE Output as the app's own
microphone, or it will end up listening to itself.

Without the cable the app still runs, but only for monitoring in your
headphones, because other programs can't reach the cleaned audio. The app tells
you when the cable is missing and has a button that takes you to the download.

---

## Getting started

The app is a single file, `Hush.exe`. There's nothing to install and
nothing else to download.

**Get the program** in one of two ways:

- **Download it:** get `Hush.exe` from the
  [latest release](https://github.com/karwan-ali/hush/releases/latest).
  Windows may show a SmartScreen warning the first time, because the program
  isn't signed. Click *More info → Run anyway*.
- **Build it yourself:** install Rust from <https://rustup.rs> (the default
  options are fine, including the Visual Studio C++ build tools it offers), then
  run this in the repository folder:

  ```
  cargo build --release
  ```

  The program ends up in `target\release\Hush.exe`.

Put the .exe wherever you like, for example in a folder under `Documents`, and
double-click it.

**Want it on the desktop?** Open *Settings → General* and click *Create desktop
shortcut*. You get a shortcut with the app's own icon on the desktop and in the
Start Menu. The same tab has *Start automatically with Windows*. Both point at
wherever the .exe is when you click them, so move it to its final folder first.

The app doesn't open a window when it starts. It goes straight to the system
tray in the bottom right corner: look for a rounded square with a sound wave
whose bars shrink to dots at the edges. Click the `^` arrow if the icon is
hidden, and drag it out if you want to keep it visible.

### Coming from Mic Noise Cancel?

Download `Hush.exe`, put it where `MicNoiseCancel.exe` was and delete the old
file. Quit the old app from the tray first. The first time Hush starts, it
takes over everything the old name left behind:

- your settings, log and downloaded speech models move from
  `%APPDATA%\MicNoiseCancel` and `%LOCALAPPDATA%\MicNoiseCancel` to the `Hush`
  folders next to them,
- *Start automatically with Windows* is moved over and points at `Hush.exe`,
- *Mic Noise Cancel* shortcuts on the desktop and in the Start Menu are
  replaced with *Hush* shortcuts.

Your meeting recordings stay where they are.

**Coming from the Python version?** Your settings carry over the same way. If
you had *Start automatically with Windows* turned on, Hush points it at itself
instead of Python.

---

## Language

The app starts in the language Windows itself uses: Swedish on a Swedish
Windows, English everywhere else. To change it:

- right-click the tray icon → **Språk / Language**, or
- use the **Språk / Language** picker at the top right of the settings window.

That menu is labelled in both languages on purpose, so you can find it even if
the app is currently speaking one you don't read. The choice is saved and
applies right away to the menu, the settings window, notifications and error
messages. Even an error that's already on screen switches language.

---

## The tray menu

Right-click the icon:

| Item | What it does |
|---|---|
| **Noise reduction on** | Turns processing on and off. Off passes the audio straight through. |
| **Level** | Light, Balanced or Aggressive. |
| **Neural network** | Off, RNNoise or DeepFilterNet: the network that cleans the audio first. See [Neural networks](#neural-networks). |
| **Microphone** | Which microphone is read. |
| **Send to** | Where the cleaned audio goes, normally *CABLE Input*. |
| **Monitor in headphones** | Lets you hear the result yourself. Useful while tuning, but turn it off afterwards. |
| **Meetings...** | Opens the meetings window. See [Meetings](#meetings). |
| **Start / Stop recording** | Records a meeting straight from the tray, with the choices last made in the meetings window. |
| **Settings...** | Opens the window below. Clicking the icon does the same. |
| **Språk / Language** | Svenska or English. |
| **Restart audio** | For when you've changed or plugged in audio hardware. |
| **Quit** | Closes the app. |

The icon is a sound wave: tall bars in the middle for your voice, shrinking to
dots at the edges where the noise is hushed. Its colour shows the state:

| Icon | Means |
|---|---|
| Green | Noise reduction is on. |
| Light grey with a line through it | Noise reduction is off; the audio passes straight through. |
| Dark grey | The audio isn't running. |
| Red | Something went wrong. Hover over the icon to see what. |

The program file, the desktop shortcut and the Start Menu use the green icon.

---

## Settings

**Hover over any setting** to see what it does and when it's worth changing.
The tables below summarise the same text.

The **General** tab has the devices, the three levels, level meters,
monitoring, startup and the shortcut button. The meters show input and output
levels live, along with whether speech is being detected right now. They're the
quickest way to check that the microphone actually works. The input meter shows
the level after the neural network, and when *Minimum voice level* is on, a line
on it marks where that level is.

The **Advanced** tab has the same level meters at the top, so you can watch them
while you tune, and the controls behind the levels:

| Control | Meaning |
|---|---|
| **Reduction strength** | How hard steady noise is reduced while you speak. Higher gives a cleaner background but can sound slightly metallic. |
| **High-pass filter** | Cuts low-frequency rumble, fan thump and knocks on the desk. |
| **Input / output gain** | For a microphone that's too quiet or too loud. A limiter prevents clipping. |
| **Silence completely between sentences** | The noise gate. With it off, the app does plain noise reduction. |
| **Gate depth** | How quiet the pauses get. -60 dB is effectively silent. |
| **Voice threshold** | How much speech it takes to open the gate. **This is the one to try first** if something sounds wrong. |
| **Minimum voice level** | How loud a sound must be to open the gate. Keeps out a colleague talking in the room, as long as you're much closer to the microphone than they are. Off by default. |
| **Hold time** | How long the gate stays open after the last syllable. |
| **Attack / release** | How quickly the gate opens and closes. |
| **Neural network** | Off, RNNoise (light) or DeepFilterNet (best). See [Neural networks](#neural-networks). |
| **Max reduction (DFN)** | How far DeepFilterNet may push the noise down. 100 dB means no limit. Only used with DeepFilterNet. |

Changes are heard immediately. Everything is saved in
`%APPDATA%\Hush\config.json`, with the log next to it as `app.log`.
Esc or *Close* closes the window; the app keeps running in the tray.

The **Meetings** tab shows whether the speech models are downloaded, the Ollama
address (with a *Test* button), whether reasoning models may think first, how
much text the model sees at once, and where the recordings are kept.

### If something sounds wrong

- **Word endings or quiet words get cut off:** raise *Hold time* to 250-350 ms,
  or lower *Voice threshold* half a step.
- **Background noise slips through in the pauses:** raise *Voice threshold*.
- **A colleague's voice comes through while you're quiet:** set *Minimum voice
  level*, not *Voice threshold*. Speak normally and watch the *In* meter, let
  your colleague speak, and put the slider between the two. The line on the
  meter shows where it is, and the *Out* meter turns green when the gate opens. This works with a headset, where your
  voice is roughly 25-30 dB louder at the microphone than someone a couple of
  metres away. With a laptop microphone the difference is usually too small.
- **The voice sounds hollow or watery:** lower *Reduction strength* to
  18-22 dB, or pick Balanced.
- **There's a click when the gate opens:** raise *Attack* to 15-20 ms.
- **Barking, clatter or chatter gets through:** pick *DeepFilterNet* as the
  neural network.
- **With DeepFilterNet the room sounds unnaturally dead:** lower *Max
  reduction (DFN)* to 20-30 dB, so a little of it is left in.
- **The voice is distorted with DeepFilterNet as soon as *Max reduction* goes
  above 6 dB:** that was a bug in 2.1.0, fixed in 2.1.1. Update the app.

---

## Meetings

The app can also record meetings, write them out as text and summarise them.
Everything runs on your own computer; nothing is sent anywhere.

**Recording.** The meetings window records your microphone and the computer's
sound together, so both sides of a Teams or Zoom call end up in one file. The
microphone is by default the one noise reduction uses, recorded as the
**cleaned** signal while noise reduction runs, so the recording has the same
quiet background the others hear. You can pick another microphone in the
list; it is recorded as is (cleaned only if it's the one noise reduction is
running on). Uncheck the microphone to record only the computer's sound, or pick *None* as the speaker
to record only yourself. The two meters show that both sides are coming in.
Recordings are 16 kHz mono WAV files named after when they started, for
example `2026-09-30_140512.wav`. Closing the window doesn't stop a
recording, and the tray tooltip shows how long it has run. If the app or the
computer crashes, the recording up to that point is kept.

**Library.** Every recording is listed with its name, date, length and whether
it has been transcribed and summarised. Search finds text in names,
transcripts and summaries, upper or lower case alike (å, ä and ö
included), the date fields narrow the list,
and a click on a column header sorts by it. Rename, play, show in Explorer,
export or delete a recording from the panel on the right.

**Transcription.** Pick the speech model: *Whisper small (Swedish)*,
*Whisper small (English)*, *Canary 1B v2 (Swedish)* or *Canary 1B v2
(English)*. Whisper runs on
[whisper.cpp](https://github.com/ggml-org/whisper.cpp), built into the
program. Swedish uses
[KB-Whisper small](https://huggingface.co/KBLab/kb-whisper-small) from the
National Library of Sweden; English uses the original Whisper small, because
KB-Whisper turns English speech into Swedish. The model (a few hundred MB) is
downloaded from Hugging Face the first time it's needed and kept in
`%LOCALAPPDATA%\Hush\models`. Silence is skipped before the model
runs, which both speeds it up and stops Whisper from inventing text in quiet
stretches. Transcription runs on the processor.

The other two choices are
[**Canary 1B v2**](https://huggingface.co/nvidia/canary-1b-v2) from NVIDIA.
It's one multilingual model that handles both Swedish and English, often more
accurately than Whisper small, but it's larger (about 1 GB, downloaded the
first time from Ilya Stupakov's
[ONNX export](https://huggingface.co/istupakov/canary-1b-v2-onnx)) and
slower. It runs on the processor through
[ONNX Runtime](https://onnxruntime.ai), which is built into the program.
Speech is fed to it in pieces of up to 30 seconds, cut in pauses, and each
piece becomes one line of the transcript.

**Summaries** come from a language model running in
[Ollama](https://ollama.com), which you install separately and give a model,
for example `ollama pull qwen3:8b`. The summary has fixed headings (summary, key
points, decisions, action items, open questions) and is written in Swedish or
English, whichever you choose next to the button. Long meetings are summarised in parts
and then put together. The text appears as it's written, and a job can be
cancelled.

Jobs run one at a time in the background. You can close the window meanwhile,
and the tray says when a job is done.

**Coming from Meeting Summarizer?** The recordings stay where they are
(`Documents\MeetingSummarizer`) and show up as they are, and the first start
carries its settings over (folder, language, Ollama address and model).

## How it works

Audio is processed in 10 ms blocks at 48 kHz. For each block:

0. **Neural network** (RNNoise or DeepFilterNet, if one is chosen) removes
   what it recognises as noise. See [Neural networks](#neural-networks).
1. **High-pass filter** removes rumble below about 90 Hz.
2. **Noise estimate.** A sliding minimum per frequency band over 1.6 seconds
   tracks the background level. The gaps between syllables expose the floor, so
   no speech/silence decision is needed. A running minimum always sits a bit
   below the true level, but by a stable factor (measured at 2.50), so the app
   simply divides it out.
3. **Wiener filter** attenuates each band according to its signal-to-noise
   ratio, with *decision-directed* estimation to keep the metallic "musical
   noise" down.
4. **Speech detection.** The score is the mean of `log(1 + SNR)` across the
   250-4500 Hz speech band. That beats raw band energy by a wide margin at low
   SNR: a couple of formants are enough to register, while bands with only
   noise in them contribute almost nothing.
   The score says how far a sound stands above the background, not how loud it
   is, so a voice across the room scores about as high as yours once the neural
   network has removed the room around it. *Minimum voice level* adds what
   distance does change: with it on, a frame must also be that loud (in dBFS,
   after the high-pass) to open the gate. Once the gate is open, 15 dB less
   keeps it open, so the quiet ends of your words aren't cut.
5. **Noise gate** that attenuates to -60 dB when nobody speaks. It's smoothed
   in decibels, so the attack and release times mean what they say.
6. **Limiter** that makes sure nothing clips.

The input and output devices run on separate clocks, so the two streams are
joined by a 40 ms ring buffer. The buffer is left alone until it drifts past a
watermark, and then it's nudged back. Ordinary jitter costs nothing, and a real
clock difference costs one faint seam every few minutes.

Measured on synthetic speech by the test suite: background reduced by 48 dB
(Balanced) and 78 dB (Aggressive), both with a headset and in a noisy room,
speech kept within 1-3 dB of the clean signal, and the gate opening 20-40 ms
after speech starts. Latency is about 50 ms, and processing takes about
0.01 ms per 10 ms block, roughly a thousand times faster than real time.

### Neural networks

Before the steps above, a neural network can clean the audio. Two are built
into the program, and you pick one under *Settings → Advanced → Neural network*
or in the tray menu:

| | RNNoise (default) | DeepFilterNet |
|---|---|---|
| Good at | steady noise, keyboards, paper, traffic | all of that, plus barking dogs, dishes, running water and background chatter |
| CPU per 10 ms block | about 0.07 ms | about 1 ms |
| Extra latency | none (counted in the 50 ms) | about 20 ms |
| Memory | under 1 MB | about 40 MB, only while it's selected |

**RNNoise** is a small network, built in as
[nnnoiseless](https://github.com/jneem/nnnoiseless), a Rust port of
[Xiph's rnnoise](https://github.com/xiph/rnnoise).

**DeepFilterNet** is [DeepFilterNet 3](https://github.com/Rikorose/DeepFilterNet)
by Hendrik Schröter, a much larger network, run with the
[tract](https://github.com/sonos/tract) inference engine. The model ships
inside the .exe, so there's still nothing extra to download. On the test
suite's synthetic speech it takes the background down by 23 dB on its own,
with speech within 0.5 dB of the clean signal. On a real recording of speech in
0 dB noise it lowers the pauses by about 30 dB and lifts SI-SDR from 6 to 20 dB
(RNNoise: 16 dB). The app's own noise reduction
and gate still run after it. *Max reduction (DFN)* caps how far it pushes the
noise down: at 100 dB there's no cap, and 20-30 dB leaves a trace of the room,
which some people find sounds more natural. The slider works while you talk.
(CPU figures are from the test suite on a 4-core cloud machine.)

DeepFilterNet doesn't run in the audio callback like everything else does. Its
model state can't be moved between threads, so it gets a high-priority thread
of its own: the microphone callback hands each block over and that thread runs
the whole chain. The model loads in about 0.2 seconds when you select it, stays
loaded while it's selected (switching devices doesn't load it again), and is
unloaded, thread and memory both, when you pick something else. If it ever
fails to load, the app falls back to RNNoise and says so in `app.log`.

Choose *Off* if your voice sounds odd with either network, or the computer is
very slow.

### Memory

The app is written in Rust and talks to Windows directly, with no runtime, no
GUI framework and no browser engine. A few things keep it small:

- The **settings window only exists while it's open.** Closing it destroys
  every control and hands the memory back to Windows.
- **Audio buffers are allocated once** when the streams open. The audio
  callbacks never allocate, which also keeps them free of hiccups. (The
  DeepFilterNet thread is the exception: tract allocates a little as it runs,
  which is one reason it has a thread of its own.)
- **RNNoise's network weights are read straight from the program file** (87 KB)
  instead of being copied into memory.
- **Icons are drawn in code** at exactly the size the taskbar asks for.
- Windows converts the output to the cable's format itself, so the app doesn't
  resample the output.

---

## Limitations

- **Needs the virtual cable** for other programs to reach the audio.
- **About 1.6 seconds** after starting, the app is still learning the room, and
  audio passes almost untouched during that time.
- **One voice at a time.** The app tells *speech* from *noise*, not *your voice*
  from *someone else's*. A colleague talking clearly next to you will be heard,
  and the neural network makes their voice as clean as yours by removing the
  room around it. *Minimum voice level* keeps them out while you're quiet, as
  long as they're much quieter at the microphone than you are. While you speak
  the gate is open, so a colleague talking at the same time is still heard;
  filtering them out would take speaker recognition, which this app doesn't
  have.
- **At very low SNR** (your voice less than about 3 dB above the background)
  the gate becomes unreliable. Try Balanced, or move the microphone closer.
- **No echo cancellation.** Use headphones. Speaker sound picked up by the
  microphone is treated like any other sound.
- **Meeting transcription runs on the processor only.** There is no GPU
  support.
- **The automated tests cover the signal processing, not the Windows parts.**
  The test suite runs on any platform, so it checks the DSP, ring buffer,
  resampler, settings and translations, but not the tray, the settings window
  or the audio devices. On every push, a Windows machine on GitHub builds the
  program, starts it and checks that it keeps running. Beyond that, the Windows
  parts are tested by hand, and if something fails there, `app.log` says why.

---

## Tests

```
cargo test --release
```

GitHub runs the same tests on Linux with `cargo test --profile ci-test`, which
optimizes like release but skips the slow link-time optimization of the
shipped exe.

- **Signal processing:** perfect reconstruction, noise reduction and speech
  preservation in two kinds of room, gate behaviour and onset latency, the
  level reading in dBFS, *Minimum voice level* keeping out a voice 30 dB quieter
  than yours while yours gets through, the limiter, live parameter changes, and robustness against silence and
  overdriven input.
- **Neural networks:** DeepFilterNet loads, removes noise and keeps speech in
  both rooms, never mutes a frame or skips a stage, leaves loud speech
  undistorted at full attenuation, respects its attenuation limit (also when it
  changes mid-stream),
  survives silence and full-scale input, and runs well faster than real time.
  Its worker thread runs back-to-back sessions, delivers every block, drops
  audio rather than growing if it falls behind, and shuts down cleanly.
  RNNoise and *Off* behave as before.
- **Ring buffer and resampler:** wrap-around, overflow, drift trimming and
  padding, and rate accuracy.
- **Settings:** presets, the neural network choice (including files written
  before DeepFilterNet was added), and reading the JSON file the Python version
  wrote, including bad values.
- **Meetings:** the library (case-insensitive search including å, ä and ö, Swedish sorting,
  date ranges, renaming, deleting, and reading a database the Python version
  wrote), WAV writing and crash repair, mixing two sources that drift apart,
  resampling, finding speech in silence and mapping times back, model file
  choice, splitting and summarising a long meeting, and the job queue.
- **Translations:** every string has both languages, with matching
  placeholders. A string missing in one language doesn't even compile.

The tests run on Windows, Linux and macOS. The program itself only builds for
Windows.

---

## Project layout

```
Cargo.toml          dependencies and build settings
build.rs            draws the program icon and embeds it with the manifest
res/app.manifest    themed controls, DPI awareness
src/
  main.rs           entry point
  app.rs            ties it all together: tray menu, startup, the UI thread
  dsp.rs            noise reduction, speech detection, noise gate
  engine.rs         audio streams, ring buffers, watchdog
  neural.rs         RNNoise, DeepFilterNet and the DeepFilterNet worker thread
  ring.rs           ring buffer with clock-drift correction
  resample.rs       resampling for microphones that don't run at 48 kHz
  devices.rs        device discovery and virtual cable detection
  settings.rs       the settings window
  tray.rs           the system tray icon
  i18n.rs           every user-visible string, in Swedish and English
  config.rs         saved settings and presets
  autostart.rs      start with Windows
  shortcut.rs       desktop and Start Menu shortcuts
  icon_draw.rs      the icons, drawn in code
  log.rs            app.log
  win.rs            small Win32 helpers
  meeting/
    window.rs       the meetings window
    recorder.rs     records microphone and computer sound to a WAV file
    wav.rs          WAV files, resampling and mixing
    library.rs      the recording library (SQLite)
    transcriber.rs  model download, speech detection and whisper.cpp
    canary.rs       Canary 1B v2 with ONNX Runtime
    summarizer.rs   Ollama and the summary prompts
    jobs.rs         the background job queue
    date.rs         dates and durations
```

### Adding or changing text

All user-visible text lives in `src/i18n.rs`, with both languages side by side
under one name. Use `t(S::SomeName)` in the code instead of writing the text
inline. Log messages are the exception: they stay in English and don't go
through the table.

---

## License

[MIT](LICENSE). Use it, change it and ship it, just keep the copyright notice.

The built-in DeepFilterNet code and model are by Hendrik Schröter and are
dual-licensed under MIT and Apache-2.0; see the
[DeepFilterNet repository](https://github.com/Rikorose/DeepFilterNet).

ONNX Runtime, built into the program, is by Microsoft under the MIT license.
Canary 1B v2 is not part of the program: it's downloaded on first use and is
NVIDIA's, under CC BY 4.0.
