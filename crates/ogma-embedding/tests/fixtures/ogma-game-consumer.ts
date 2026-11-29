import { complete, math, maybe, parse, type Direction, type game } from "ogma:game";

const optionalHealth: number | undefined = maybe(10);
const score: number = 9001;
const stats: game.Stats = { health: optionalHealth, score };
const direction: Direction = { __ogma_variant: "Diagonal", x: 1, y: 0 };
const vector: game.Vec2 = { x: 3, y: 4 };
const parsed: number = parse("42");
const completed: void = complete();
const sum: number = math.add(19, 23);

void stats;
void direction;
void vector;
void parsed;
void completed;
void sum;
