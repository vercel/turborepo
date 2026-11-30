# Solid web app

A [Solid 2](https://www.solidjs.com/) single-page application built with Vite and shared `@repo/ui` components.

## Setup

Use the Node.js and pnpm versions documented in the [example README](../../README.md). Install dependencies with `pnpm install` from the example root, not this app directory.

Run the following commands from the example root.

## Developing

```sh
pnpm --filter web dev

# Open the app in a browser
pnpm --filter web dev --open
```

## Building

```sh
pnpm --filter web build
pnpm --filter web preview
```

This app uses `@solidjs/vite-plugin` and `@solidjs/web` instead of SolidStart and Nitro because the current SolidStart release does not support Solid 2. Existing route URLs are preserved through client-side routing with `@solidjs/router`.

The production build writes static files to `apps/web/dist/`. Deploy that directory to a static host with an `index.html` fallback for application routes, including direct visits and browser refreshes. There is no generated Node server or server-side rendering. Use `preview` instead of the removed `start` command to inspect the build locally; Vite preview is not a production server.
