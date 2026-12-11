# Cache tool downloads in CI

`turbo setup` saves verified tool downloads in the `downloads` subdirectory of the tool store. Cache only that subdirectory between runs. Each runner creates its own installed tools, permissions, links, and repository records.

To use the same cache path across operating systems, set `TURBO_TOOL_STORE` to an absolute path outside your checkout. Use the same value for setup and subsequent tasks. If you omit it, Turbo uses the default store listed in `turbo setup --help`.

For example, in a GitHub Actions job with `turbo` installed and `turbo.lock` checked out:

```yaml
- name: Set the tool store for the rest of the job
  shell: bash
  run: echo "TURBO_TOOL_STORE=$RUNNER_TEMP/turbo-tools" >> "$GITHUB_ENV"

- name: Create the private Windows store before restoring downloads
  if: runner.os == 'Windows'
  run: turbo setup --plan --tools-only --frozen

- uses: actions/cache@v5
  with:
    path: ${{ env.TURBO_TOOL_STORE }}/downloads
    key: turbo-downloads-${{ runner.os }}-${{ runner.arch }}-${{ hashFiles('turbo.lock') }}
    restore-keys: |
      turbo-downloads-${{ runner.os }}-${{ runner.arch }}-

- run: turbo setup --tools-only
```

On Windows, let Turbo create the store before the cache action creates its parent directories. Otherwise, the store can inherit permissions that Turbo rejects.

Turbo verifies each cached artifact against its expected size limit and digests before use. If a file is missing or corrupt, Turbo downloads and verifies a replacement. You can delete `downloads` without affecting installed tools. Use a private cache if the artifacts are private.

Setup can still request registry metadata, and tools such as `rustup` manage their own downloads. Restoring `downloads` does not replace an installed tool store for `--offline`.
