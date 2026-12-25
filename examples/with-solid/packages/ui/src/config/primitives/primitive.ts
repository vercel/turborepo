import type { JSX } from "@solidjs/web";

// Native element and prop types for shared components.
type ButtonElement = HTMLButtonElement;
type PrimitiveButtonProps = JSX.IntrinsicElements["button"];
type DivElement = HTMLDivElement;
type PrimitiveDivProps = JSX.IntrinsicElements["div"];
type SpanElement = HTMLSpanElement;
type PrimitiveSpanProps = JSX.IntrinsicElements["span"];

export type {
  ButtonElement,
  PrimitiveButtonProps,
  DivElement,
  PrimitiveDivProps,
  SpanElement,
  PrimitiveSpanProps,
};
