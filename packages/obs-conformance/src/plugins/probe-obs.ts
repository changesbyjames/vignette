/**
 * The `probe` kind's OBS plugin. Each part of the plugin contract it uses leaves a trace the
 * harness reads back:
 *
 * - `load` and `create` count into the input's settings (`vignette_probe.loads`, `.generation`), so
 *   a load per process and a re-create per changed prop of a `recreate` probe show in OBS state;
 * - `inputKinds` picks the input kind (`browser_source`, or `color_source_v3` without it), and
 *   `audio` asks for the source's channel on a browser input;
 * - `canvas`, `assets.resolve`, `frames` and `port` land in the settings (`port` as whether one was
 *   given, since its number varies by run);
 * - `sourceFile` holds a page the plugin writes, which OBS shows and the harness hashes;
 * - `update` rewrites the settings and page, `dispose` and `event` send a vendor request through
 *   `request`, so they show as one-shot commands;
 * - `fail` makes `create` or `update` reject, which must become a source error.
 *
 * @module
 */
import { writeFile } from "node:fs/promises";

import type { ShowEvent } from "@strangecyan/vignette";
import type {
  ObsHandle,
  ObsInput,
  ObsPluginContext,
  ObsSourcePlugin,
} from "@strangecyan/vignette/obs";

import type { Probe } from "./probe.js";

type ProbeSource = Parameters<typeof probeObs.create>[0];

/** The vendor name of the requests that mark a probe's lifetime. */
const VENDOR = "vignette-conformance";

/** Loads in this process; a runtime loads a plugin once before its first `create`. */
let loads = 0;
/** Creates per source ID in this process. */
const generations = new Map<string, number>();

/** Renders `probe` sources in OBS, using every member of the plugin contract. */
export const probeObs: ObsSourcePlugin<typeof Probe> = {
  kind: "probe",
  load() {
    loads += 1;
    return Promise.resolve();
  },
  /** Fails on purpose, or counts a generation and gathers what the context gives, then renders. */
  async create(source, context) {
    if (source.props.fail === "create") throw new Error("The probe failed to create, on purpose.");
    const generation = (generations.get(source.id) ?? 0) + 1;
    generations.set(source.id, generation);
    const port = await context.port();
    const file = source.props.page ? await context.sourceFile(source.id, ".html") : undefined;
    const probe = new ProbeState(
      source,
      context,
      generation,
      Number.isInteger(port) && port > 0,
      file,
    );
    await probe.render();
    return probe.handle();
  },
};

/** One probe's lifetime: what it shows, and how many updates it has taken. */
class ProbeState {
  private updates = 0;
  private asset: string | undefined = undefined;

  constructor(
    private source: ProbeSource,
    private readonly context: ObsPluginContext,
    private readonly generation: number,
    private readonly portAssigned: boolean,
    private readonly file: string | undefined,
  ) {}

  /** The handle, with `update` unless the probe asks to be re-created on change. */
  handle(): ObsHandle<typeof Probe> {
    // `input` is read on every convergence, so it is a getter over the current state.
    const current = () => this.input();
    const dispose = () => this.mark("dispose");
    const event = (showEvent: ShowEvent) => this.mark(`event:${showEvent.kind}`);
    if (this.source.props.recreate) {
      return {
        get input() {
          return current();
        },
        dispose,
        event,
      };
    }
    return {
      get input() {
        return current();
      },
      update: (next) => this.update(next),
      dispose,
      event,
    };
  }

  /** Resolves the asset and writes the page, if the probe has them. */
  async render(): Promise<void> {
    const { asset, label } = this.source.props;
    this.asset = asset === undefined ? undefined : await this.context.assets.resolve(asset);
    if (this.file !== undefined) {
      await writeFile(this.file, `<!doctype html><title>${label}</title><p>${label}</p>\n`);
    }
  }

  private async update(next: ProbeSource): Promise<void> {
    if (next.props.fail === "update") throw new Error("The probe failed to update, on purpose.");
    this.source = next;
    this.updates += 1;
    await this.render();
    await this.mark("update");
  }

  /**
   * A browser input showing the probe's page, its frame or a blank page, with audio; without
   * browser sources in OBS, a color input. Both carry what the probe saw in `vignette_probe`.
   */
  private input(): ObsInput {
    const browser = this.context.inputKinds.has("browser_source");
    const { props, size, id } = this.source;
    const { width, height } = this.context.canvas;
    const probe = {
      label: props.label,
      loads,
      generation: this.generation,
      updates: this.updates,
      canvas: `${String(width)}x${String(height)}`,
      // OBS cannot keep a null in settings (it reads back as {}), so no asset is "".
      asset: this.asset ?? "",
      portAssigned: this.portAssigned,
    };
    if (!browser) {
      return {
        kind: "color_source_v3",
        settings: { width: size.width, height: size.height, vignette_probe: probe },
      };
    }
    const common = { width: size.width, height: size.height, vignette_probe: probe };
    if (this.file !== undefined) {
      return {
        kind: "browser_source",
        settings: { is_local_file: true, local_file: this.file, ...common },
        audio: true,
      };
    }
    const url = props.frame === undefined ? "about:blank" : this.context.frames(props.frame, id);
    return { kind: "browser_source", settings: { url, ...common }, audio: true };
  }

  /** Marks a moment of the probe's lifetime with a vendor request about its input. */
  private async mark(lifecycle: string): Promise<void> {
    await this.context
      .request(this.source.id, "CallVendorRequest", {
        vendorName: VENDOR,
        requestType: "probe",
        requestData: { lifecycle, label: this.source.props.label },
      })
      // A real OBS has no such vendor, and a disposed input may be gone; the mark is best effort.
      .catch(() => undefined);
  }
}
