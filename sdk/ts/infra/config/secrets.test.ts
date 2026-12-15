import {beforeEach, expect, mock, test} from 'bun:test';

const cached = mock(() => 'configured');
let override: Buffer | null = null;
mock.module('../internal/runtime/mod', () => ({
  RT: {secret: () => ({cached})},
}));
mock.module('../internal/testing/scope', () => ({
  testMode: true,
  lookupScope: () => ({native: {secret: () => override}}),
}));

const {secret, optionalSecret} = await import('./secrets');

beforeEach(() => {
  cached.mockClear();
  override = null;
});

for (const declare of [secret, optionalSecret]) {
  test(`${declare.name} reads the configured value once and honors each override`, () => {
    const key = declare('Key');
    override = Buffer.from('first');
    expect(key()).toBe('first');
    expect(cached).not.toHaveBeenCalled();

    override = null;
    expect(key()).toBe('configured');
    override = Buffer.from('second');
    expect(key()).toBe('second');
    override = null;
    expect(key()).toBe('configured');
    expect(cached).toHaveBeenCalledTimes(1);
  });

  test(`${declare.name} caches an empty string but never a failed read`, () => {
    cached.mockImplementationOnce(() => {
      throw new Error('unavailable');
    });
    cached.mockReturnValueOnce('');
    const key = declare('Key');
    expect(() => key()).toThrow('unavailable');
    expect(key()).toBe('');
    expect(key()).toBe('');
    expect(cached).toHaveBeenCalledTimes(2);
  });
}
