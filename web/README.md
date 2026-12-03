# Softscreen Browser Sender

This directory contains the browser-based screen-sharing sender served by Softscreen over HTTPS for desktop Chrome and Brave.

## Building

Install Node.js 24 or later (with `npm`) along with the native build dependencies for your platform (see [Building Softscreen](../docs/building.md)).

From the repository root, install the web packages once and build Softscreen:

```sh
npm --prefix web ci
cargo build --locked
```

Cargo automatically builds the web sender with Vite whenever its source files change and embeds the production HTML, JavaScript, CSS, and font into the Softscreen binary. Once `npm --prefix web ci` has completed and Cargo dependencies are fetched, `cargo build --locked --offline` works offline.

## Useful Commands

Run these from the repository root:

- `npm --prefix web run check` — Type-check the TypeScript sources.
- `npm --prefix web test` — Run the browser sender unit tests.
- `npm --prefix web run build` — Type-check and write a standalone production copy of the assets to `web/dist/`.

To cast from a browser, open the receiver's HTTPS URL in desktop Chrome or Brave. See [Using Softscreen](../docs/usage.md#casting-from-chrome-or-brave).
