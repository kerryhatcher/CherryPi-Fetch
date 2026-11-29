# cherrypi-fetch for Pi

A Pi package that provides the `fetch_page` tool and a skill for rendering JavaScript-heavy public pages with [cherrypi-fetch](https://github.com/kerryhatcher/CherryPi-Fetch).

Install the package with either command:

```sh
pi install npm:cherrypi-fetch-pi
pi install git:github.com/kerryhatcher/CherryPi-Fetch
```

Install the `cherrypi-fetch` binary separately and make it available on your PATH. On Linux and macOS, use `cargo binstall cherrypi-fetch` or download a prebuilt archive from [GitHub Releases](https://github.com/kerryhatcher/CherryPi-Fetch/releases). On Windows, download the release ZIP and keep `libEGL.dll` and `libGLESv2.dll` next to `cherrypi-fetch.exe`. See the [installation instructions](https://github.com/kerryhatcher/CherryPi-Fetch#install) for details and checksums.

Ask Pi to fetch a page, or call `fetch_page` with a URL. For structured Markdown output, use `{"url": "https://example.com/", "format": "markdown"}` (requires cherrypi-fetch 0.3.0 or newer). The default format is plain text.
