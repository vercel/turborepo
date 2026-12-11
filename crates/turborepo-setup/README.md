# Cache tool downloads in CI

Set `TURBO_SETUP_DOWNLOAD_CACHE` to an absolute directory outside the checkout. If the variable is unset, empty, or relative, `turbo setup` skips the download cache.

Save this directory between runs instead of the installed tool store. A new runner can reuse the archives while `turbo setup` creates its own permissions, links, and repository records.

For example, after checking out a repository with `turbo.lock` and installing `turbo`, add these steps to a GitHub Actions job:

```yaml
- uses: actions/cache@v5
  with:
    path: ${{ runner.temp }}/turbo-downloads
    key: turbo-downloads-${{ runner.os }}-${{ runner.arch }}-${{ hashFiles('turbo.lock') }}
    restore-keys: |
      turbo-downloads-${{ runner.os }}-${{ runner.arch }}-

- run: turbo setup --tools-only
  env:
    TURBO_SETUP_DOWNLOAD_CACHE: ${{ runner.temp }}/turbo-downloads
```

Turbo checks the size and expected digest of each cached artifact before use. If the file is missing or corrupt, Turbo downloads and verifies a replacement. You can delete the directory at any time. Use a private cache if the artifacts are private.

The cache stores verified tool downloads only. Setup can still request registry metadata, and tools such as `rustup` manage their own downloads. Restoring this directory does not replace an installed tool store for `--offline`.
