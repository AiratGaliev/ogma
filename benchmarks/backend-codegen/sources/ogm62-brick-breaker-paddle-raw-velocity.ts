// Numeric leaf extracted from the pinned cge-experiments Brick Breaker
// updatePaddle implementation (rust-brick-breaker/scripts/game.ts, line 290).
// Input resolution, boundary checks and EngineApi/physics effects remain portable.
function brickBreakerPaddleRawVelocity(direction: number): number {
    return direction * 8.0;
}
