function sumFiveMapped(scale: number, bias: number, initialSum: number): number {
    let index: number = 0;
    let sum: number = initialSum;
    while (index < 5) {
        const mapped: number = index * scale - bias;
        sum = sum - mapped;
        index = index + 1;
    }
    return sum;
}
