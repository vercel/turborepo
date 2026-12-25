# Solid docs app

A [Solid 2](https://www.solidjs.com/) single-page application built with Vite, with Vitest component tests and shared `@repo/ui` components.

## Setup

Use the Node.js and pnpm versions documented in the [example README](../../README.md). Install dependencies with `pnpm install` from the example root, not this app directory.

Run the following commands from the example root.

## Developing

```sh
pnpm --filter docs dev

# Open the app in a browser
pnpm --filter docs dev --open
```

## Building

```sh
pnpm --filter docs build
pnpm --filter docs preview
```

This app uses `@solidjs/vite-plugin` and `@solidjs/web` instead of SolidStart and Nitro because the current SolidStart release does not support Solid 2. Existing route URLs are preserved through client-side routing with `@solidjs/router`.

The production build writes static files to `apps/docs/dist/`. Deploy that directory to a static host with an `index.html` fallback for application routes, including direct visits and browser refreshes. There is no generated Node server or server-side rendering. Use `preview` instead of the removed `start` command to inspect the build locally; Vite preview is not a production server.

## Testing

Tests use Vitest and Solid 2's native `render` from `@solidjs/web`, with DOM queries such as `getByRole` and asynchronous assertions using `waitFor` from `@testing-library/dom`. User interactions use `@testing-library/user-event`, and assertions use `@testing-library/jest-dom`. The Solid 1 `@solidjs/testing-library` adapter is no longer used.

```sh
pnpm --filter docs test
pnpm --filter docs test-watch
pnpm --filter docs test-ui
```
