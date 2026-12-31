/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-5 | 2026-12-19
import { describe, expect, it } from 'vitest'
import { ruleFor, senderAddress, senderDomain, typedPattern, withRule, withoutRule } from './senderRules'

describe('senderAddress', () => {
  it.each([
    ['Serious Eats <Newsletter@SeriousEats.com>', 'newsletter@seriouseats.com'],
    ['"Eats, Serious" <hi@seriouseats.com>', 'hi@seriouseats.com'],
    ['chef@example.com', 'chef@example.com'],
    ['  chef@example.com ', 'chef@example.com'],
    ['(unknown)', ''],
    ['', ''],
    [undefined, ''],
    ['Chef <not an address>', ''],
  ])('%s', (sender, address) => {
    expect(senderAddress(sender)).toBe(address)
  })

  it('has a domain only when it has an address', () => {
    expect(senderDomain('A <a@news.example.com>')).toBe('news.example.com')
    expect(senderDomain('(unknown)')).toBe('')
  })
})

describe('typedPattern', () => {
  it('trims, lower-cases and drops a leading @', () => {
    expect(typedPattern('  @SeriousEats.com ')).toBe('seriouseats.com')
  })
})

describe('ruleFor', () => {
  const rules = [
    { pattern: 'seriouseats.com', mode: 'always' },
    { pattern: 'promo@seriouseats.com', mode: 'never' },
    { pattern: 'example.org', mode: 'never' },
  ]

  it('finds a rule by address, by domain, or by a parent of the domain', () => {
    expect(ruleFor('A <chef@seriouseats.com>', rules)).toEqual(rules[0])
    expect(ruleFor('A <chef@mail.seriouseats.com>', rules)).toEqual(rules[0])
    expect(ruleFor('A <x@example.org>', rules)).toEqual(rules[2])
  })

  // ai: claude-sonnet-5-6 | 2026-12-31
  it('lets an address rule beat its domain either way, and a subdomain beat its parent', () => {
    const exceptions = [
      { pattern: 'list.com', mode: 'never' },
      { pattern: 'chef@list.com', mode: 'always' },
      { pattern: 'food.list.com', mode: 'always' },
    ]
    expect(ruleFor('Chef <chef@list.com>', exceptions)).toEqual(exceptions[1])
    expect(ruleFor('A <a@food.list.com>', exceptions)).toEqual(exceptions[2])
    expect(ruleFor('A <other@list.com>', exceptions)).toEqual(exceptions[0])
  })

  it('applies a never address under an always domain, and ignores a lookalike domain', () => {
    expect(ruleFor('A <promo@seriouseats.com>', rules)).toEqual(rules[1])
    expect(ruleFor('A <chef@notseriouseats.com>', rules)).toBeNull()
    expect(ruleFor('(unknown)', rules)).toBeNull()
  })
})

describe('withRule / withoutRule', () => {
  it('replaces the rule for a pattern instead of adding a second', () => {
    const rules = [{ pattern: 'a.com', mode: 'always' }, { pattern: 'b.com', mode: 'never' }]
    expect(withRule(rules, 'a.com', 'never')).toEqual([{ pattern: 'b.com', mode: 'never' }, { pattern: 'a.com', mode: 'never' }])
    expect(withoutRule(rules, 'b.com')).toEqual([{ pattern: 'a.com', mode: 'always' }])
  })
})
