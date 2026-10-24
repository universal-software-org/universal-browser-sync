import { describe, expect, it } from 'vitest';

import { checkNewPassphrase, passphraseStrength } from '@/entrypoints/options/passphrase';

describe('passphrase strength', () => {
  it('turns down short, repetitive or one-kind passphrases', () => {
    for (const weak of ['Summer2024!', 'password1234', 'qwertyuiop123', 'abababababababab', 'aaaaaaaaaaaA1!']) {
      expect(passphraseStrength(weak), weak).toMatchObject({ strong: false });
    }
  });

  it('turns down passphrases containing the login or server name', () => {
    const related = ['alice.wonder@example.com', 'https://sync.example.com'];
    expect(passphraseStrength('Alice and the Rabbit 7', related)).toMatchObject({ strong: false });
    expect(passphraseStrength('my sync box is great', related).advice).toContain('“sync”');
    expect(passphraseStrength('lantern quiver mosaic thimble', related).strong).toBe(true);
  });

  it('accepts several words, or a shorter mix of kinds', () => {
    for (const strong of ['lantern quiver mosaic thimble', 'u7#Lq9!zR2@v', 'Tiger-Lamp-42x']) {
      expect(passphraseStrength(strong), strong).toEqual({ strong: true, advice: '' });
    }
  });

  it('says what is wrong: too short, too weak, or not matching', () => {
    expect(() => checkNewPassphrase('short', 'short')).toThrow('at least 12 characters');
    expect(() => checkNewPassphrase('password1234', 'password1234')).toThrow('too easy to guess');
    expect(() => checkNewPassphrase('lantern quiver mosaic thimble', 'lantern quiver mosaic thimbles')).toThrow(
      'do not match',
    );
    expect(() => checkNewPassphrase('lantern quiver mosaic thimble', 'lantern quiver mosaic thimble')).not.toThrow();
  });
});
