# Releasing ZXraw Explorer

Releases are built by GitHub Actions (`.github/workflows/release.yml`) from a version tag. The
workflow makes a **draft** release. A person checks it and publishes it.

## Steps

1. **Set the version.** On Linux or macOS: `packaging/bump-version.sh x.y.z` (add `--dry-run`
   to see what changes first). On Windows: `packaging\release.ps1 -Version x.y.z -SkipTests`
   does the same bump and also builds locally. Both set `[workspace.package] version` in
   `Cargo.toml` and `#define AppVersion` in `packaging/zxraw.iss`, and refresh the workspace
   entries in `Cargo.lock`. Running either again with the same version changes nothing.
2. **Commit, tag, push.**

   ```sh
   git commit -am "Release x.y.z"
   git tag vx.y.z
   git push origin HEAD vx.y.z
   ```

3. **The Release workflow builds a draft.** The tag push starts it. It:
   * checks that the tag (`vx.y.z`) equals the `Cargo.toml` workspace version, and stops if not;
   * **Windows** (`windows-latest`): builds `ZXraw-Explorer-x.y.z-x64.zip`,
     `ZXraw-Explorer-x.y.z-Setup-x64.exe`, and `SHA256SUMS.txt` in parallel with a dedicated
     `windows-test` job (which runs the workspace tests that `ci.yml`'s Windows job runs). Both
     use `Swatinem/rust-cache` so warm releases only recompile workspace crates.
   * **Linux** (`ubuntu-24.04`): `packaging/linux/build-linux.sh` with `Swatinem/rust-cache` and
     `mold`. Output: `ZXraw-Explorer-x.y.z-x86_64.AppImage`, `zxraw_x.y.z_amd64.deb`,
     `SHA256SUMS-linux.txt`;
   * **Verify** (read-only): checks the version again and the six files against both checksum
     files, and that `SHA256SUMS.txt` lists the installer;
   * **Publish** (the only job with `contents: write`): creates the draft release `vx.y.z` with the
     six files (or replaces the files of an existing draft). It refuses to touch a release that is
     already published, and never creates a tag. (If a tag push finds the release is already
     published — e.g. uploaded locally — the workflow skips cleanly.)
4. **Check the draft and publish it.** Download the files from the draft, check them, write the
   user-facing notes, then:

   ```sh
   gh release edit vx.y.z --draft=false --notes-file notes.md
   ```

   The in-app update check sees only published, non-draft, non-prerelease releases, and refuses an
   installer that `SHA256SUMS.txt` does not list. `SHA256SUMS-linux.txt` is separate and is not
   read by the Windows updater.

## Running the workflow by hand

*Actions › Release › Run workflow* (or `gh workflow run release.yml`) takes:

* `tag`: a `vx.y.z` tag.
* `publish` (default off): when checked, the workflow builds the existing tag `tag` and drafts its
  release, as a push would. When unchecked (a dry run), it builds the branch the workflow is run
  on, checks its `Cargo.toml` version against `tag`, verifies the six files and keeps them only as
  run artifacts (`release-windows`, `release-linux`, 14 days). The `publish` job, the only one with
  write access, is skipped, so no release or tag is created or changed. Use it to test the
  workflow:

  ```sh
  gh workflow run release.yml --ref <branch> -f tag=v<version in Cargo.toml>
  ```

  `workflow_dispatch` works only once `release.yml` is on the default branch.

## Building locally instead

* **Fast cross-machine release (~1–2 min warm):** `packaging/release-fast.sh x.y.z` (add `--publish`
  to publish immediately) builds Windows on `pc-hummer` and Linux inside an Ubuntu 24.04 Docker
  container on `gl752v` in parallel using permanent warm Cargo caches, verifies all six SHA-256
  checksums locally, and uploads straight to GitHub Releases. Published releases are automatically
  skipped by `release.yml`.
* Windows only: `packaging\release.ps1 -Version x.y.z` builds and tests everything and prints the
  `gh release create` command (see its header).
* Linux only: `packaging/release-linux.sh x.y.z` builds the Linux files for a version already set in
  the tree and prints the `gh release upload` command. See `packaging/linux/README.md`.
