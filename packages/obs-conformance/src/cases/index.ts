import type { ConformanceCase } from "../case.js";
import { basicCase } from "./basic.case.js";
import { failuresCase } from "./failures.case.js";
import { layoutCase } from "./layout.case.js";
import { mediaAudioCase } from "./media-audio.case.js";
import { moqCase } from "./moq.case.js";
import { oldObsCase } from "./old-obs.case.js";
import { operatorCase } from "./operator.case.js";
import { outageCase } from "./outage.case.js";
import { pagesCase } from "./pages.case.js";
import { pluginCase, pluginFallbackCase } from "./plugin.case.js";
import { restartCase } from "./restart.case.js";
import { scenesCase } from "./scenes.case.js";
import { sharedSourcesCase } from "./shared-sources.case.js";
import { sourceLifecycleCase } from "./source-lifecycle.case.js";

/** Every case, by the name of its fixture directory. */
export const CASES: ReadonlyMap<string, ConformanceCase> = new Map<string, ConformanceCase>([
  ["basic", basicCase],
  ["layout", layoutCase],
  ["scenes", scenesCase],
  ["shared-sources", sharedSourcesCase],
  ["source-lifecycle", sourceLifecycleCase],
  ["media-audio", mediaAudioCase],
  ["pages", pagesCase],
  ["restart", restartCase],
  ["operator", operatorCase],
  ["outage", outageCase],
  ["failures", failuresCase],
  ["old-obs", oldObsCase],
  ["plugin", pluginCase],
  ["plugin-fallback", pluginFallbackCase],
  ["moq", moqCase],
]);
