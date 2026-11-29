import type { MissingType } from "./missing.js";
import { type MissingSpecifier } from "./missing-specifier.js";
type Value = number;
interface Box<T extends Value = Value> { value: T }
declare const ambientOnly: string;
function identity<T extends Value = Value>(value: T): T { return value; }
const typed = identity(40)! satisfies Value;
const casted: Value = <Value>identity(40);
export const result: Value = typed + (casted - 40) + 2;
export type { Value };
