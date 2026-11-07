/** Runs calls one after another: each starts when the one before it has settled, whether it succeeded or failed. */
export class Serial {
  private tail: Promise<unknown> = Promise.resolve();

  run<T>(fn: () => Promise<T>): Promise<T> {
    const result = this.tail.then(fn);
    // A failed call doesn't stop the ones after it.
    this.tail = result.catch(() => undefined);
    return result;
  }
}

/** Like `Serial`, but calls with different keys run in parallel; only calls with the same key take turns. */
export class KeyedSerial {
  private readonly tails = new Map<string, Promise<unknown>>();

  run<T>(key: string, fn: () => Promise<T>): Promise<T> {
    const result = (this.tails.get(key) ?? Promise.resolve()).then(fn);
    const tail = result.catch(() => undefined);
    this.tails.set(key, tail);
    void tail.then(() => {
      if (this.tails.get(key) === tail) this.tails.delete(key);
    });
    return result;
  }
}
