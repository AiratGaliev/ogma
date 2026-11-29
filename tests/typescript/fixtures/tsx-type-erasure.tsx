type Value = number;
function identity<T extends Value = Value>(value: T): T { return value; }
export const marker: Value = identity(7);
