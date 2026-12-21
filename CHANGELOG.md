## Unreleased

* Update dnix to 0.1.1 and pin the native build and CI to the matching
  release commit. CI runs one Nix build at a time on WSL2 to reduce disk use.
* **Breaking change:** `Libmwc.startMwcMqsListener` is asynchronous and
  returns a `MwcMqsListenerStartResult` saying whether it started a listener,
  kept the wallet's running one, kept another wallet's, or deferred to the
  preferred wallet. It throws with the native error when the listener cannot
  start. Only one listener runs per process: `allowTakeover: true` replaces
  another wallet's listener and makes the wallet preferred once its listener
  runs. A listener left running by an earlier Dart isolate, as after a hot
  restart, is replaced by the next start.
* `ListenerManager.lastExitError` holds why the last listener that ended on
  its own ended.
* **Breaking change:** `Libmwc.stopMwcMqsListener` takes the `wallet` whose
  listener to stop and returns whether it stopped. A listener still shutting
  down stays registered to its wallet; that wallet's next stop, or a start
  that needs the slot, finishes stopping it. `releasePreference: true` gives
  up the wallet's priority when it closes.
* **Breaking change:** `Libmwc.txFinalize` returns `posted`, false when the
  finalized transaction could not be broadcast.
* **Breaking change:** `Message.message` and `Message.messageSig` are null
  when the native value is null, instead of the string `'null'`.
* Native results are treated as errors only when they start with `Error`,
  so a result that merely contains the word is no longer rejected.
* The fee estimate uses the same smallest-output selection as the
  transaction it estimates.
* Wallet-aware Slatepack encoding and decoding run under the wallet mutex.
* Slatepack receive, finalize and init, and Slatepack encoding and decoding,
  run on a background isolate.

* Update dnix to support native Windows source and development builds through
  WSL2, including the `wsl_distribution` user define and fixes for paths
  containing percent escapes. Source builds still verify the existing
  native-library hashes.
* **Breaking change:** the native library now comes from
  [dnix](https://github.com/cypherstack/dnix). By default the build hook
  downloads the library of the release `dnix.lock` names and verifies its
  SHA-256; with the `build` user define set to `source` it builds the same
  library with Nix, on Linux, an Apple Silicon Mac, or Windows via WSL2. The
  `native_build`, `prebuilt_manifest_url` and `prebuilt_manifest_sha256` user
  defines are no longer read: pinning this package's commit pins its
  libraries.
* When native build inputs change, CI checks the outputs from four hosts
  against `dnix.lock`. The default branch publishes the release it names.
* A Linux arm64 library, which before could only be built from source.

## 0.0.1

* TODO: Describe initial release.
