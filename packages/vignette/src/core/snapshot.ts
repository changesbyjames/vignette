import { z } from "zod";

import { AudioChannelSchema, MixSchema } from "./audio.js";
import {
  ContentAlignmentSchema,
  HorizontalAlignmentSchema,
  InsetsSchema,
  RectSchema,
  SizeSchema,
  VerticalAlignmentSchema,
} from "./geometry.js";
import { StableIdSchema } from "./ids.js";

// ---------------------------------------------------------------------------------------------
// Authoring values: what `<Show>` and `<Layer>` accept. Validated by the composer.
// ---------------------------------------------------------------------------------------------

/** Fixed output dimensions and optional frame rate of a show. */
export const CanvasSchema = z
  .object({
    width: z.number().positive(),
    height: z.number().positive(),
    frameRate: z.number().positive().optional(),
  })
  .readonly();
/** Fixed output dimensions and optional frame rate of a show. */
export type Canvas = z.output<typeof CanvasSchema>;

/** A CSS-like percentage length. */
export const PercentageSchema = z.templateLiteral([z.number(), "%"]);
/** A CSS-like percentage length. */
export type Percentage = z.output<typeof PercentageSchema>;

/** A Yoga length that always resolves to a numeric size. */
export const DefiniteLengthSchema = z.union([z.number(), PercentageSchema]);
/** A Yoga length that always resolves to a numeric size. */
export type DefiniteLength = z.output<typeof DefiniteLengthSchema>;

/** A Yoga length in pixels, percent, or automatic sizing. */
export const LengthSchema = z.union([z.number(), PercentageSchema, z.literal("auto")]);
/** A Yoga length in pixels, percent, or automatic sizing. */
export type Length = z.output<typeof LengthSchema>;

/** A non-negative Yoga length that always resolves to a numeric size: gaps and padding. */
export const SpacingSchema = z.union([z.number().nonnegative(), PercentageSchema]);
/** A non-negative Yoga length that always resolves to a numeric size: gaps and padding. */
export type Spacing = z.output<typeof SpacingSchema>;

/** One value for every edge, or individual edge values. */
function edges<T extends z.ZodType>(value: T) {
  return z.union([
    value,
    z
      .object({
        top: value.optional(),
        right: value.optional(),
        bottom: value.optional(),
        left: value.optional(),
      })
      .readonly(),
  ]);
}

/** Main-axis direction for a flex container. */
export const FlexDirectionSchema = z.enum(["row", "row-reverse", "column", "column-reverse"]);
/** Main-axis direction for a flex container. */
export type FlexDirection = z.output<typeof FlexDirectionSchema>;

/** Distribution of children along a flex container's main axis. */
export const JustifyContentSchema = z.enum([
  "flex-start",
  "center",
  "flex-end",
  "space-between",
  "space-around",
  "space-evenly",
]);
/** Distribution of children along a flex container's main axis. */
export type JustifyContent = z.output<typeof JustifyContentSchema>;

/** Cross-axis alignment accepted by Yoga layout nodes. */
export const AlignSchema = z.enum(["auto", "flex-start", "center", "flex-end", "stretch"]);
/** Cross-axis alignment accepted by Yoga layout nodes. */
export type Align = z.output<typeof AlignSchema>;

/** Margin of one or every edge. */
export const MarginSchema = edges(LengthSchema);
/** Margin of one or every edge. */
export type Margin = z.output<typeof MarginSchema>;

/** Padding of one or every edge. */
export const PaddingSchema = edges(SpacingSchema);
/** Padding of one or every edge. */
export type Padding = z.output<typeof PaddingSchema>;

/** An offset from one edge of the parent, for `top`, `right`, `bottom` and `left`. */
export const OffsetSchema = z.union([DefiniteLengthSchema, z.literal("auto")]);
/** An offset from one edge of the parent, for `top`, `right`, `bottom` and `left`. */
export type Offset = z.output<typeof OffsetSchema>;

/**
 * The Yoga flexbox properties a layer's `style` accepts, and nothing else. Names follow React
 * Native. Omitted values keep Yoga's defaults, except that `flexDirection` defaults to `column`.
 */
export const LayoutStyleSchema = z
  .object({
    width: LengthSchema.optional(),
    height: LengthSchema.optional(),
    minWidth: DefiniteLengthSchema.optional(),
    minHeight: DefiniteLengthSchema.optional(),
    maxWidth: DefiniteLengthSchema.optional(),
    maxHeight: DefiniteLengthSchema.optional(),
    aspectRatio: z.number().positive().optional(),
    margin: MarginSchema.optional(),
    padding: PaddingSchema.optional(),
    gap: SpacingSchema.optional(),
    rowGap: SpacingSchema.optional(),
    columnGap: SpacingSchema.optional(),
    flex: z.number().nonnegative().optional(),
    flexDirection: FlexDirectionSchema.optional(),
    flexGrow: z.number().nonnegative().optional(),
    flexShrink: z.number().nonnegative().optional(),
    flexBasis: LengthSchema.optional(),
    justifyContent: JustifyContentSchema.optional(),
    alignItems: AlignSchema.exclude(["auto"]).optional(),
    alignSelf: AlignSchema.optional(),
    position: z.enum(["relative", "absolute"]).optional(),
    top: OffsetSchema.optional(),
    right: OffsetSchema.optional(),
    bottom: OffsetSchema.optional(),
    left: OffsetSchema.optional(),
  })
  .strict()
  .readonly();
/** The Yoga flexbox properties a layer's `style` accepts. */
export type LayoutStyle = z.output<typeof LayoutStyleSchema>;

/** How a source's content is scaled into its layer. */
export const FitSchema = z.enum(["cover", "contain", "stretch"]);
/** How a source's content is scaled into its layer. */
export type Fit = z.output<typeof FitSchema>;

/** Where content sits inside its layer when `fit` leaves space or crops; centered by default. */
export const LayerAlignSchema = z
  .object({
    horizontal: HorizontalAlignmentSchema.optional(),
    vertical: VerticalAlignmentSchema.optional(),
  })
  .readonly();
/** Where content sits inside its layer when `fit` leaves space or crops. */
export type LayerAlign = z.output<typeof LayerAlignSchema>;

/** Pixels removed from each edge of the source before fitting. */
export const CropSchema = z
  .object({
    top: z.number().nonnegative().optional(),
    right: z.number().nonnegative().optional(),
    bottom: z.number().nonnegative().optional(),
    left: z.number().nonnegative().optional(),
  })
  .readonly();
/** Pixels removed from each edge of the source before fitting. */
export type Crop = z.output<typeof CropSchema>;

/** A layer's presentation props, apart from its `id` and `style`. */
export const LayerPropsSchema = z
  .object({
    fit: FitSchema.optional(),
    align: LayerAlignSchema.optional(),
    crop: CropSchema.optional(),
    opacity: z.number().min(0).max(1).optional(),
    rotation: z.number().optional(),
    visible: z.boolean().optional(),
  })
  .readonly();
/** A layer's presentation props, apart from its `id` and `style`. */
export type LayerProps = z.output<typeof LayerPropsSchema>;

/**
 * What a pending boundary does with the content it showed while different content loads: `none`
 * drops it at once; `previous` keeps showing it until the new content is ready.
 */
export const PendingHoldSchema = z.enum(["none", "previous"]);
/** What a pending boundary does with the content it showed while different content loads. */
export type PendingHold = z.output<typeof PendingHoldSchema>;

// ---------------------------------------------------------------------------------------------
// The snapshot: immutable compiled desired state, the payload of every `update` message.
// ---------------------------------------------------------------------------------------------

/** Props of one source: whatever its kind's schema produced, as JSON. */
export const SourcePropsSchema = z.record(z.string(), z.json()).readonly();
/** Props of one source: whatever its kind's schema produced, as JSON. */
export type SourceProps = z.output<typeof SourcePropsSchema>;

/**
 * One source instance. `kind` names its `defineSource`; `props` are validated by that kind's
 * schema; `size` is the content size the kind reported for fitting. `audio` is its channel,
 * present exactly when the source carries audio.
 */
export const SourceSchema = z
  .object({
    id: StableIdSchema,
    kind: z.string().min(1),
    props: SourcePropsSchema,
    size: SizeSchema,
    audio: AudioChannelSchema.optional(),
  })
  .readonly();
/** One source instance. */
export type Source = z.output<typeof SourceSchema>;

/**
 * Fitted destination, source crop and alignment of one item's content. `destination` and
 * `sourceCrop` are computed from the source's declared `size`.
 *
 * `fit` is set when the content is the whole source (the layer sets no `crop`) fitted into the
 * item's `frame` with `alignment`. A target that can fit a source at its real picture size (OBS
 * bounds) may use it instead of `destination` and `sourceCrop`, so a picture whose size differs
 * from the declared one is still drawn right. It is optional so that older targets, which drop
 * it, keep reading `destination` and `sourceCrop`; snapshots from before 3.1 never carry it.
 */
export const ContentPlacementSchema = z
  .object({
    destination: RectSchema,
    sourceCrop: InsetsSchema,
    alignment: ContentAlignmentSchema,
    fit: FitSchema.optional(),
  })
  .readonly();
/** Fitted destination, source crop and alignment of one item's content. */
export type ContentPlacement = z.output<typeof ContentPlacementSchema>;

/**
 * One laid-out layer that places a source. Coordinates are absolute canvas pixels. `clip` is set
 * only when the canvas cuts the frame.
 */
export const ItemSchema = z
  .object({
    id: StableIdSchema,
    sourceId: StableIdSchema,
    frame: RectSchema,
    placement: ContentPlacementSchema,
    clip: RectSchema.optional(),
    visible: z.boolean(),
    opacity: z.number(),
    rotation: z.number(),
  })
  .readonly();
/** One laid-out layer that places a source. */
export type Item = z.output<typeof ItemSchema>;

/**
 * One `<Pending>` boundary of a scene: where content may still be loading, and what to show
 * meanwhile. The snapshot says only what the content and the fallback are; which of them shows is
 * each target's own state, decided from whether its medium has drawn the content's sources.
 *
 * `content` names the boundary's items in the scene's `items`, so a target that knows nothing of
 * boundaries draws the content and nothing else. `fallback` items are in no other list; a target
 * stacks them at index `at` of `items` (above the content), hidden until it shows them. Their
 * sources are in the snapshot's `sources` like any other.
 */
export const PendingBoundarySchema = z
  .object({
    /** The boundary's key: unique in the scene and stable across snapshots. */
    id: StableIdSchema,
    /** IDs of the scene's items that are this boundary's content. */
    content: z.array(StableIdSchema).readonly(),
    /** How many of the scene's `items` are drawn beneath the fallback. */
    at: z.number().int().nonnegative(),
    fallback: z.array(ItemSchema).readonly(),
    hold: PendingHoldSchema,
  })
  .readonly();
/** One `<Pending>` boundary of a scene. */
export type PendingBoundary = z.output<typeof PendingBoundarySchema>;

/**
 * One compiled scene: its items in rendering order, back to front, and `audio`, the sources with
 * no picture it places (heard while the scene is shown, never laid out). Absent when there are
 * none. `pending` lists the scene's `<Pending>` boundaries; it is optional so that targets from
 * before boundaries, which drop it, draw each boundary's content as ordinary items, and snapshots
 * from before them never carry it.
 */
export const SnapshotSceneSchema = z
  .object({
    id: StableIdSchema,
    items: z.array(ItemSchema).readonly(),
    audio: z.array(StableIdSchema).readonly().optional(),
    pending: z.array(PendingBoundarySchema).readonly().optional(),
  })
  .readonly();
/** One compiled scene: its items in rendering order, back to front, and its pictureless sources. */
export type SnapshotScene = z.output<typeof SnapshotSceneSchema>;

/** Complete immutable desired state of a show at one revision. */
export const SnapshotSchema = z
  .object({
    revision: z.number().int().nonnegative(),
    id: StableIdSchema,
    canvas: CanvasSchema,
    activeScene: StableIdSchema.optional(),
    sources: z.array(SourceSchema).readonly(),
    scenes: z.array(SnapshotSceneSchema).readonly(),
    /** The master bus; absent means `DEFAULT_MIX`. */
    mix: MixSchema.optional(),
  })
  .readonly();
/** Complete immutable desired state of a show at one revision. */
export type Snapshot = z.output<typeof SnapshotSchema>;
