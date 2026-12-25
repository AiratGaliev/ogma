// Host-backed slice extracted from BrickBreakerGame.updatePaddle
// (rust-brick-breaker/scripts/game.ts, pinned OGM-100 source).
// Input/button/gamepad resolution remains owned by the portable EngineApi adapter.
// The numeric leaf is separately admitted to native AOT by the current OGM-63 subset.
import { setLinearVelocity } from "ogma:brick-breaker-engine";

function brickBreakerUpdatePaddle(
    paddleId: number,
    direction: number,
    x: number
): number {
    let normalizedDirection = direction;
    if (normalizedDirection < -1) normalizedDirection = -1;
    if (normalizedDirection > 1) normalizedDirection = 1;
    let velocity = brickBreakerPaddleRawVelocity(normalizedDirection);
    if ((x <= -3.95 && velocity < 0) || (x >= 3.95 && velocity > 0)) {
        velocity = 0;
    }
    setLinearVelocity(paddleId, velocity, 0);
    return velocity;
}
