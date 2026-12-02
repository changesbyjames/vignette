import { Children, createElement, type ReactElement, type ReactNode } from "react";

import type {
  LayerHostProps,
  PendingHostProps,
  SceneHostProps,
  ShowHostProps,
  UseHostProps,
} from "./host-types.js";

/** React children accepted by show primitives. */
export interface ChildrenProps {
  readonly children?: ReactNode;
}

/** Props of `<Show>`: the show's ID, canvas and optionally the scene targets should show. */
export interface ShowProps extends ShowHostProps, ChildrenProps {}

/**
 * The root of a show. Its children are scenes and shared sources: a source declared here with an
 * `id` is one live instance that any scene can place with `<Use>`.
 */
export function Show(props: ShowProps): ReactElement {
  const { children, ...host } = props;
  const element: ShowHostProps = host;
  return createElement("show", element, children);
}

/** Props of `<Scene>`. */
export interface SceneProps extends SceneHostProps, ChildrenProps {}

/** One scene of a show: a flex container of layers filling the canvas. */
export function Scene(props: SceneProps): ReactElement {
  const { children, ...host } = props;
  const element: SceneHostProps = host;
  return createElement("scene", element, children);
}

/**
 * Props of `<Layer>`: Yoga `style`, how its content is fitted (`fit`, `align`, `crop`), its
 * presentation (`opacity`, `rotation`, `visible`) and an optional explicit `id`.
 */
export interface LayerElementProps extends LayerHostProps, ChildrenProps {}

/**
 * A layer either places one source or groups other layers for layout. Only layers that place a
 * source become objects in a target; groups are virtual flex boxes.
 */
export function Layer(props: LayerElementProps): ReactElement {
  const { children, ...host } = props;
  const element: LayerHostProps = host;
  return createElement("layer", element, children);
}

/** Props of `<Use>`: the ID of the shared source to place. */
export type UseProps = UseHostProps;

/** Places a shared source, declared at show level with an `id`, in the enclosing layer. */
export function Use(props: UseProps): ReactElement {
  const element: UseHostProps = { source: props.source };
  return createElement("use", element);
}

/** Props of `<Pending>`: the `fallback` shown while its children load, and `hold`. */
export interface PendingProps extends PendingHostProps, ChildrenProps {
  /**
   * What shows over the children while they are not ready: a source, or layers. It fills the
   * layer the `<Pending>` is in, is placed all the time and hidden, so it shows at once and its
   * own sources are already loaded. No `<Pending>` may be inside.
   */
  readonly fallback?: ReactNode;
}

/**
 * A boundary around content that may still be loading, like React's `<Suspense>` for a target's
 * medium: the show says where loading may happen and what to show meanwhile, and each target
 * decides, from whether it has drawn the content's sources, which is showing. Nothing is reported
 * back to the composer.
 *
 * It changes nothing about its children: they are laid out, identified and drawn as if it were
 * not there, whether they are layers or the one source of the enclosing `<Layer>`. The target
 * shows `fallback` exactly while a source among them has not drawn, and hides it once all have;
 * anything about how the fallback appears (a delay, a minimum time, a late second stage) is the
 * fallback's own content to do. With `hold="previous"`, when the children become a different
 * source the target keeps showing the old one, over the new one as it loads, and
 * removes it once the new one has drawn. A source is a different source when its `id` differs: the same `id` with new props is
 * one source updated in place, which cannot be held.
 */
export function Pending(props: PendingProps): ReactElement {
  const { children, fallback, ...host } = props;
  const element: PendingHostProps = host;
  const fallbackElement = createElement("fallback", KEYED, fallback);
  return createElement("pending", element, ...Children.toArray(children), fallbackElement);
}

/** The fallback's props: keyed, so it never trades places with a keyless child. */
const KEYED = { key: "vignette:fallback" } as const;
