function dynamicFallback(left, right) {
    return left + right;
}

function nativeTransitionFallback(callee, receiver, argument) {
    return callee.call(receiver, argument);
}

function runOgm66NativeBridge(bridge) {
    const makeTarget = function(extra) {
        return function(value) {
            return this.base + value.offset + extra + globalThis.innerBridge();
        };
    };
    const receiver = { base: 35 };
    receiver.bridge = bridge;
    return receiver.bridge(makeTarget(11), { offset: 7 });
}

function runOgm66ThrowBridge(bridge) {
    const makeTarget = function() {
        return function(value) {
            throw value.marker;
        };
    };
    const receiver = { base: 0 };
    receiver.bridge = bridge;
    return receiver.bridge(makeTarget(), { marker: 73 });
}

function runOgm66CancelBridge(bridge) {
    const makeTarget = function() {
        return function(value) {
            globalThis.cancelInner();
            return this.base + value.offset;
        };
    };
    const receiver = { base: 35 };
    receiver.bridge = bridge;
    return receiver.bridge(makeTarget(), { offset: 7 });
}
