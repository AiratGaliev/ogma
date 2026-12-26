import { setLinearVelocity } from "ogma:brick-breaker-engine";

function coverageNumericControl(value: number): number {
    let result: number = 0;
    for (let index: number = 0; index < 3; index = index + 1) {
        if (index < 2) {
            result = result + value;
        } else {
            result = result - value;
        }
    }
    return result;
}

function coverageNumericLeaf(value: number): number {
    return value + 1;
}

function coverageDirectCall(value: number): number {
    function addOne(amount: number): number {
        return amount + 1;
    }
    return addOne(value);
}

function coverageClosureCapture(value: number): number {
    const offset: number = 3;
    const add = (amount: number): number => amount + offset;
    return add(value);
}

function coverageDynamicProperty(value: any): any {
    return value.answer;
}

function coverageArrayElement(values: number[], index: number): number {
    return values[index];
}

function coveragePropertyWrite(value: any, answer: number): any {
    value.answer = answer;
    return value;
}

function coverageThrow(value: number): number {
    if (value < 0) {
        throw value;
    }
    return value;
}

function coverageHostCall(paddleId: number, velocity: number): number {
    setLinearVelocity(paddleId, velocity, 0);
    return velocity;
}
