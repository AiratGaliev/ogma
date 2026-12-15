function sumFiveMapped(scale: number, bias: number): number {
    let index: number = 0;
    let sum: number = 0;
    while (index < 5) {
        const mapped: number = index * scale + bias;
        sum = sum + mapped;
        index = index + 1;
    }
    return sum;
}
