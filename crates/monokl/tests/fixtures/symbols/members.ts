export class Cart {
  private items: string[] = [];
  static readonly limit = 10;

  get size(): number { return this.items.length; }

  has(item: string): boolean {
    return this.items.includes(item); }

  clear(): void {
    this.items = [];
    this.notify();
  }

  notify(): void;
  notify(): void {}
}

export abstract class Shape {
  abstract area(): number;
}

export namespace Checkout {
  export class Session {
    start(): void {}
    finish(): void {
      console.log('done');
    }
  }

  export function total(): number {
    return 0;
  }

  namespace Internal {
    export const hidden = 1;
  }
}

const Store = class {
  load() { return []; }
};

export const api = {
  fetch() { return 1; },
  post: () => {
    return 2;
  },
  name: 'api',
};
