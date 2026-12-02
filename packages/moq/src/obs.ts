/**
 * The `moq` kind for `@strangecyan/vignette/obs`: the `vignette-moq-obs` plugin, which plays each
 * source in a stock media source (`ffmpeg_source`) fed RTMP by a local
 * [`moq`](https://github.com/moq-dev/moq) CLI relay that subscribes to the broadcast.
 *
 * ```sh
 * vignette obs https://show.example.com/stream --source @strangecyan/vignette-moq/obs
 * ```
 *
 * The relay runs `moq` from `PATH`, or the executable named by `VIGNETTE_MOQ_CLI`. The plugin is
 * a Rust executable (`packages/moq/obs-plugin`) shipped in this platform's
 * `@strangecyan/vignette-moq-obs-<os>-<arch>` package.
 *
 * @module
 */
import { platformBinary, type ObsPlugin } from "@strangecyan/vignette/obs";

/** The `moq` plugin for the OBS runtime. Its binary resolves when read. */
export const moqObs: ObsPlugin = {
  get binary() {
    return platformBinary(import.meta.url, "@strangecyan/vignette-moq-obs", "vignette-moq-obs");
  },
};
