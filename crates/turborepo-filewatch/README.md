# turborepo-filewatch

## Purpose

File events from the operating system, in a consistent order on every platform. The watcher owns the platform backends, the subscription registry, and the cookie files that order events.

Watchers that derive repository state from these events live in `turborepo-repository-watcher`.

## Architecture

```
turborepo-filewatch
    ├── FileSystemWatcher
    │   ├── macOS: FSEvents (custom impl)
    │   ├── Linux: inotify (recursive)
    │   └── Windows: ReadDirectoryChanges
    ├── WatchSource / WatchSubscription
    └── CookieWriter / CookieWatcher
```

Platform differences:
- macOS: No recursive watch, no ancestor watching
- Linux: Recursive watch, watches ancestors
- Windows: No recursive watch, watches ancestors

## Notes

Event processing must be fast to avoid lag. The common pattern is: accumulate events in one thread, process in another. Uses `tokio::sync::Notify` or intervals to coordinate. A `Lagged` event indicates the receiver fell behind.
