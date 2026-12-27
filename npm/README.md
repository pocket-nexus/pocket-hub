# pocket-hub

Pocket Hub connects handheld devices that run
[Pocket applets](https://applets.pocket.nexus) to this computer: it installs
applets on them, makes the network requests the applets ask for, and runs the
applets' services.

```sh
npx pocket-hub daemon start     # start it in the background
npx pocket-hub daemon enable    # and at every login
npx pocket-hub pair             # pair a device that shows a code
npx pocket-hub daemon status
npx pocket-hub daemon logs -f
npx pocket-hub daemon stop
```

A service is a package of its own, from this computer, npm or GitHub:

```sh
npx pocket-hub service install npm:@someone/weather
npx pocket-hub service install github:someone/pocket-weather/service
npx pocket-hub services
```

A service's code runs as you, with your files and your network. Install the
ones you trust.

There are builds for macOS and Linux, on arm64 and x64. The source is
[pocket-nexus/pocket-hub](https://github.com/pocket-nexus/pocket-hub).
