import { Vec2, math, maybe, parse, type Direction, type game } from "ogma:game";

const optionalHealth: number | undefined = maybe(10);
const score: bigint = 9_007_199_254_740_993n;
const stats: game.Stats = { health: optionalHealth, score };
const direction: Direction = { kind: "Diagonal", x: 1, y: 0 };
const vector: game.Vec2 = { x: 3, y: 4 };
const length: number = Vec2.length.call(vector);
Vec2.set.call(vector, 6, 8);
const parsed = parse("42");
const sum: number = math.add(19, 23);

void stats;
void direction;
void vector;
void length;
void parsed;
void sum;
