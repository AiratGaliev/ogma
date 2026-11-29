import { complete, math, maybe, parse, type Direction, type game } from "ogma:game";

const optionalHealth: number | undefined = maybe(10);
const score: bigint = 9_007_199_254_740_993n;
const stats: game.Stats = { health: optionalHealth, score };
const direction: Direction = { __ogma_variant: "Diagonal", x: 1, y: 0 };
const vector: game.Vec2 = {
  x: 3,
  y: 4,
  length() { return Math.hypot(this.x, this.y); },
  set(x, y) { this.x = x; this.y = y; },
};
const length: number = vector.length();
vector.set(6, 8);
const parsed = parse("42");
const completed = complete();
const sum: number = math.add(19, 23);

void stats;
void direction;
void vector;
void length;
void parsed;
void completed;
void sum;
