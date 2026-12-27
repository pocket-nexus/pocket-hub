# Pocket Hub

Pocket Hub connects handheld devices that run
[Pocket applets](https://applets.pocket.nexus) to your Mac. Set a Nintendo 3DS
up once over Wi-Fi, and from then on Pocket Hub installs applets on it from the
store or from a `.pocket` file, keeps the 3DS's software up to date, takes
screenshots of both screens and shows the console's live log. Pair an M5Stack
Tab5 with a code it shows, and Pocket Hub serves the store on the Tab5 and
opens and deletes its applets.

While a device is connected, Pocket Hub also does what the device cannot do by
itself: it makes the network requests its applets ask for, and runs *services*,
the programs on this computer that applets use.

Pocket Hub is a daemon. One command starts it on a Mac or on Linux, with
nothing to install first but [Node.js](https://nodejs.org):

```sh
npx pocket-hub daemon start
```

[The daemon](#the-daemon) has the rest. On a Mac there is also an app with a
window, for the same daemon; the pages after that are about it.

The supported devices are the **Nintendo 3DS** and the **M5Stack Tab5**, over
Wi-Fi.

## The daemon

```sh
npx pocket-hub daemon start     # start it in the background
npx pocket-hub daemon enable    # and at every login (launchd, or systemd's user instance)
npx pocket-hub daemon status
npx pocket-hub daemon logs -f
npx pocket-hub daemon restart   # after an update: the version of this command takes over
npx pocket-hub daemon stop
```

A Tab5 pairs with a code it shows: open **Settings › Mac › Pair a Computer…**
on it, choose this computer, then

```sh
npx pocket-hub pair                 # the devices that ask
npx pocket-hub pair --code 314159   # the code the Tab5 shows
```

**A service** is a package of its own, and one service can serve any number of
applets. Hub starts it when an applet needs it, or keeps it running when the
service says so:

```sh
npx pocket-hub service install npm:@someone/weather
npx pocket-hub service install github:someone/pocket-weather/service#v2
npx pocket-hub service install ./weather
npx pocket-hub services
npx pocket-hub service logs com.example.weather -f
```

**A service's code runs as you, with your files and your network.** Install the
ones you trust. [sdk/service](sdk/service/README.md) has how to write one.

**An applet** can come from its source instead of the store. Hub compiles it on
this computer for the devices you paired, and each device then offers it on its
Hub page:

```sh
npx pocket-hub applet install github:pocket-nexus/pocket-lody
npx pocket-hub applet install github:pocket-nexus/applets/hn    # a folder of a repository
npx pocket-hub applet install ./weather
npx pocket-hub applets
npx pocket-hub applet update dev.pocket-nexus.lody              # the newest source, compiled again
```

The first one also downloads the compiler. **Compiling runs code from the
applet's repository as you**, as a service does.

On a Tab5 an applet can run as machine code, which needs two compilers Hub does
not download: [tsn](https://github.com/typenoon/tsn) and Espressif's
`riscv32-esp-elf-gcc`, which comes with
[ESP-IDF](https://docs.espressif.com/projects/esp-idf/en/stable/esp32p4/get-started/).
Without them Hub installs the applet all the same, as bytecode, and says which
one it did not find.

## What you need

- A Mac with Apple silicon, on macOS 15 or later. There is no Intel build.
- A Nintendo 3DS that opens the Homebrew Launcher, on the same Wi-Fi network as
  the Mac. For the first setup, [ftpd](https://github.com/mtheall/ftpd) on the
  3DS, or a card reader for its SD card.
- Or an M5Stack Tab5 with the
  [pocket-m5](https://github.com/pocket-nexus/pocket-m5) firmware, on the same
  Wi-Fi network as the Mac. It needs no microSD card and no cable.

## Install

1. Download Pocket Hub from [hub.pocket.nexus](https://hub.pocket.nexus)
   (`Pocket-Hub-<version>-arm64.dmg`, also on the
   [latest release](https://github.com/pocket-nexus/pocket-hub/releases/latest)).
2. Open it and drag **Pocket Hub** to Applications.
3. Open it from Applications. It is signed with a Developer ID and notarized
   by Apple, so macOS asks once whether to open an app from the internet.

Pocket Hub keeps an item in the menu bar. Closing the window, or quitting the
app, leaves Pocket Hub running in the background so devices stay connected;
**Quit and Stop Pocket Hub** in the menu bar item stops it altogether. Settings
can open Pocket Hub at login.

Pocket Hub updates itself: a new version downloads in the background and is
installed when the app next quits. **Check for Updates…** in the Pocket Hub
menu looks now.

## Set up a 3DS

Choose **Add a Device…** (in the sidebar, or File › Add a Device…, ⌘N).

1. On the 3DS, open the Homebrew Launcher and start **ftpd**.
2. Pocket Hub looks for consoles running ftpd on the network. Choose yours, or
   type the address ftpd shows at the top of its screen (for example
   `192.168.1.57:5000`).
3. Pocket Hub copies the 3DS's software to the console and introduces it to
   this Mac. Keep ftpd open until it finishes.
4. On the 3DS, press START to leave ftpd, then open **Pocket Shell** from the
   Homebrew Launcher. It connects to the Mac by itself, now and every time you
   open it.

With the SD card instead: choose **Use the SD Card Instead…**, pick the card in
the Mac's card reader, then eject it, put it back in the 3DS and open Pocket
Shell.

A console can be set up with up to 8 computers. When it already has 8, open
Pocket Shell on the console and remove one in its settings.

## Add an M5Stack Tab5

A Tab5 is paired by a code it shows. Nothing is copied to it, and Pocket Hub
installs no software on it.

1. On the Tab5, open **Settings**, then **Mac**, and choose **Pair a
   Computer…**.
2. Choose this Mac in the list. The Tab5 shows a code of 6 digits, good for 5
   minutes.
3. Pocket Hub comes to the front and asks for the code. Type it and click
   **Pair**. (Add a Device… › M5Stack Tab5 shows the same steps and waits for
   the Tab5.)

The Tab5 connects by itself from then on, whenever it is on and Pocket Hub is
running. A wrong code pairs nothing; after 3 of them the Tab5 makes a new
code, and you choose the Mac on it again. Cancel tells the Tab5 that the Mac
declined.

## Applets

**Store**, at the top of the sidebar, lists every applet of the store, with or
without a device; the toolbar narrows it to the applets for one kind of
device. An applet's page says which devices it runs on, what it needs of them
and what it connects to, and **Try It** runs it right there on sample data:
nothing reaches a device or an account. **Install** asks which device when
more than one can run the applet, and says what each holds: Install, Update
when it holds an older version, Open when it holds this one.

A device's **Applets** page lists what is installed on it. Each applet can be
opened, updated when the store has a newer version, or deleted from its …
menu, where **Details** opens its page in the Store; deleting an applet also
deletes its data on the device. To install an
applet you have as a file, drop the `.pocket` file on the page.

The console's own store page lists the same applets and installs them through
Pocket Hub.

**A Tab5 installs its applets itself**: open **Mac** on its home screen, and it
lists what Pocket Hub offers for it and installs from there. The Store on the
Mac has no Install for it; its page opens and
deletes its applets and takes no dropped file: the Tab5's software does not
accept an applet sent from the computer.

Each applet's page on [applets.pocket.nexus](https://applets.pocket.nexus) has
an Install button that opens Pocket Hub on that applet. A link from a website
only shows the applet; installing is always your click in Pocket Hub.

## The rest of the window

- **Take Screenshot** (the camera in the toolbar): both screens of the console
  as they are now, saved where this Mac saves its own screenshots (the Desktop
  unless you chose another folder) and copied to the clipboard. A screenshot
  the console takes by itself is saved the same way.
- **Log**: what the console and its applets write, while you watch.
- **Details**: the device's model, software version, connection and address.
  When an update of the 3DS's software is available, the Applets page offers
  **Update Now**: the update goes over Wi-Fi and the 3DS restarts into it.

  A Tab5's page has Applets and Details alone: it takes no screenshot, sends
  no log, and its software is updated by flashing it over USB, not by Pocket
  Hub.
- **Advanced › Services**: the programs applets use on this Mac. A service
  starts when an applet needs it and stops when it is idle, unless it is one
  that keeps running. Pocket Hub
  downloads the runtime services need ([Bun](https://bun.sh)) the first time.
- **Settings**: this Mac's name as your devices show it, the app's language
  (English or Simplified Chinese), opening at login, and updates.

## Command line

The app carries `pocket-hub`, the same command line `npx pocket-hub` runs:

```sh
alias pocket-hub="'/Applications/Pocket Hub.app/Contents/Helpers/pocket-hub'"

pocket-hub status                             # starts Pocket Hub when it is not running
pocket-hub setup 3ds                          # with ftpd open on the console
pocket-hub pair                               # the devices that ask to be paired by a code
pocket-hub pair --code 314159                 # the code the Tab5 shows
pocket-hub devices
pocket-hub store                              # what the store offers
pocket-hub store details dev.pocket-nexus.hn  # what its package says it needs
pocket-hub store install dev.pocket-nexus.hn
pocket-hub device push demo.pocket            # an applet from a file
pocket-hub device shot out.png
pocket-hub device logs
pocket-hub device update                      # the 3DS's software
pocket-hub --help
```

`device` takes a device id first (`pocket-hub device 0123456789abcdef shot`);
with one device set up, the id can be left out. `--json` prints the raw
answers. `push`, `shot`, `logs` and `update` are for a 3DS; on a Tab5 they say
that the device does not take them.

## Files and network

- Pocket Hub keeps its files in `~/Library/Application Support/nexus.pocket.hub`,
  and its log in `logs/hubd.log` there. Set `POCKET_HUB_HOME` to use another
  folder.
- Devices connect to it on TCP port 8628, and find it on the local network by
  the UDP beacons it sends to port 8627. When port 8628 is taken, Pocket Hub
  says so and does not start; it does not move to another port.

## Tested hardware

Pocket Hub has run on a New Nintendo 3DS XL over Wi-Fi: setup over ftpd,
connecting and reconnecting, installing and deleting applets (from the Mac and
from the console's own store page), screenshots, the log, applets' network
requests and services, and updating the 3DS's software. An Old 3DS and other
connections have not been tried yet.

**Pocket Hub has not run with an M5Stack Tab5 itself yet.** Its pairing by a
code and the Tab5's link are tested against the link's reference device, which
pairs and links as the Tab5's software does; the Tab5's software has paired
and installed applets with the link's reference Hub
([pocket-m5 #32](https://github.com/pocket-nexus/pocket-m5/pull/32)).

## Building from source

Pocket Hub is a Rust core with a SwiftUI app.
[docs/CONTRIBUTING.md](docs/CONTRIBUTING.md) has how to build, test and change
it, and [sdk/service](sdk/service/README.md) is the SDK an applet's service is
written with.

## License

[GPL-3.0-or-later](LICENSE).
