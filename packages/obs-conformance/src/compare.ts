/**
 * Compares what a step left with what it should have. Numbers match within a tolerance, since a
 * runtime may compute a transform in another order. In subset mode (a real OBS, which reports
 * every transform field and default setting) only expected keys are compared, except in the
 * paths that list resources, where an extra scene, input or file is still a difference.
 *
 * @module
 */
import { z } from "zod";

import { JsonObjectSchema, type Json, type JsonObject } from "./fixture.js";

/** How strictly to compare. */
export interface CompareOptions {
  /** Ignore keys the actual value has and the expected one lacks, outside `strictPaths`. */
  readonly subset: boolean;
  /** Paths whose objects must have exactly the expected keys, even in subset mode. */
  readonly strictPaths?: readonly string[];
}

/** Absolute tolerance for numbers. */
const TOLERANCE = 1e-4;

const JsonNumberSchema = z.number();
type JsonNumber = z.output<typeof JsonNumberSchema>;
const JsonListSchema = z.array(z.json());
type JsonList = z.output<typeof JsonListSchema>;

/** Every difference between `expected` and `actual`, as `path: expected … actual …` lines. */
export function differences(
  expected: Json,
  actual: Json,
  options: CompareOptions,
  path = "",
): string[] {
  const expectedNumber = JsonNumberSchema.safeParse(expected);
  const actualNumber = JsonNumberSchema.safeParse(actual);
  if (expectedNumber.success && actualNumber.success) {
    return withinTolerance(expectedNumber.data, actualNumber.data)
      ? []
      : [mismatch(path, expected, actual)];
  }
  const expectedList = JsonListSchema.safeParse(expected);
  const actualList = JsonListSchema.safeParse(actual);
  if (expectedList.success && actualList.success) {
    return listDifferences(expectedList.data, actualList.data, options, path);
  }
  const expectedObject = JsonObjectSchema.safeParse(expected);
  const actualObject = JsonObjectSchema.safeParse(actual);
  if (expectedObject.success && actualObject.success) {
    return objectDifferences(expectedObject.data, actualObject.data, options, path);
  }
  return JSON.stringify(expected) === JSON.stringify(actual)
    ? []
    : [mismatch(path, expected, actual)];
}

/** Lists must have the same length; entries are compared in order. */
function listDifferences(
  expected: JsonList,
  actual: JsonList,
  options: CompareOptions,
  path: string,
): string[] {
  if (expected.length !== actual.length) {
    return [
      `${path || "."}: expected ${String(expected.length)} entries, got ${String(actual.length)}: ${JSON.stringify(actual)}`,
    ];
  }
  return expected.flatMap((entry, index) =>
    differences(entry, actual[index] ?? null, options, `${path}[${String(index)}]`),
  );
}

/**
 * Every expected key must be present and match; keys only the actual object has are differences
 * unless the comparison is a subset one outside the strict paths.
 */
function objectDifferences(
  expected: JsonObject,
  actual: JsonObject,
  options: CompareOptions,
  path: string,
): string[] {
  const found: string[] = [];
  for (const [key, value] of Object.entries(expected)) {
    const child = childPath(path, key);
    if (!Object.hasOwn(actual, key))
      found.push(`${child}: missing, expected ${JSON.stringify(value)}`);
    else found.push(...differences(value, actual[key] ?? null, options, child));
  }
  const strict = !options.subset || (options.strictPaths ?? []).includes(path);
  return strict ? [...found, ...unexpectedKeys(expected, actual, path)] : found;
}

function unexpectedKeys(expected: JsonObject, actual: JsonObject, path: string): string[] {
  return Object.entries(actual)
    .filter(([key]) => !Object.hasOwn(expected, key))
    .map(([key, value]) => `${childPath(path, key)}: unexpected ${JSON.stringify(value)}`);
}

function childPath(path: string, key: string): string {
  return path === "" ? key : `${path}.${key}`;
}

function withinTolerance(expected: JsonNumber, actual: JsonNumber): boolean {
  return Math.abs(expected - actual) <= TOLERANCE;
}

function mismatch(path: string, expected: Json, actual: Json): string {
  return `${path || "."}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`;
}
