import type { Canvas } from "@strangecyan/vignette";

/** The canvas every case uses. */
export const CANVAS: Canvas = { width: 1920, height: 1080, frameRate: 30 };

/** A layer that fills its parent. */
export const FILL = { position: "absolute", width: "100%", height: "100%" } as const;
