// Deterministic EngineApi adapter for the pinned cge-experiments Brick Breaker.
// The host import is provided by ogm:brick-breaker-engine; all game methods,
// state transitions, input sampling, physics calls and HUD updates stay in Ogma.
let __brickBreakerEntityId = 38;
let __brickBreakerSpacePressed = true;
const __brickBreakerEngine = {
    entities: {
        createRectangle: function(_options) { __brickBreakerEntityId += 1; return __brickBreakerEntityId; },
        createCircle: function(_options) { __brickBreakerEntityId += 1; return __brickBreakerEntityId; },
        createText: function(_options) { __brickBreakerEntityId += 1; return __brickBreakerEntityId; },
        setPosition: function(_entityId, _x, _y) {},
        setText: function(_entityId, _value) {},
        getPositionX: function(_entityId) { return 0; },
        getPositionY: function(_entityId) { return 0; },
        readPositions: function(_entityIds, _output) {},
        destroy: function(_entityId) {},
    },
    physics: {
        createBox: function(_options) {},
        createCircle: function(_options) {},
        setLinearVelocity: function(entityId, velocityX, velocityY) {
            return setLinearVelocity(entityId, velocityX, velocityY);
        },
        setPosition: function(_entityId, _x, _y) {},
        destroyBody: function(_entityId) {},
        collisionCount: function() { return 0; },
        collisionEntityA: function(_index) { return undefined; },
        collisionEntityB: function(_index) { return undefined; },
    },
    input: {
        isDown: function(key) { return key === "A"; },
        wasPressed: function(key) {
            if (key === "Space" && __brickBreakerSpacePressed) {
                __brickBreakerSpacePressed = false;
                return true;
            }
            return false;
        },
        gamepad: {
            connected: function() { return false; },
            leftStickX: function() { return 0; },
            isDown: function(_button) { return false; },
            wasPressed: function(_button) { return false; },
        },
    },
    audio: { playTone: function(_frequency, _durationSeconds, _volume) { return true; } },
    time: { deltaSeconds: function() { return 0.016666666666666666; } },
};
const __brickBreakerGame = (globalThis as typeof globalThis & { game: GameLifecycle }).game;
__brickBreakerGame.initialize(__brickBreakerEngine as EngineApi);
__brickBreakerGame.update(__brickBreakerEngine as EngineApi);
__brickBreakerGame.update(__brickBreakerEngine as EngineApi);
__brickBreakerGame.shutdown(__brickBreakerEngine as EngineApi);