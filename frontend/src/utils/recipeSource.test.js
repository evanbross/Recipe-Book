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
import { sourceDescription, sourceKindName, sourceLabel } from './recipeSource'

describe('sourceLabel', () => {
  it('shows who a recipe came from when the server saved it', () => {
    expect(sourceLabel({ source_type: 'email', source_originator: 'Serious Eats' })).toBe('Serious Eats')
    expect(sourceLabel({ source_type: 'web', source_originator: ' 177 Milk Street ', source_url: 'https://www.177milkstreet.com/x' })).toBe('177 Milk Street')
  })

  it('falls back to the kind for a recipe with no originator', () => {
    expect(sourceLabel({ source_type: 'email', source_originator: null })).toBe('Email')
    expect(sourceLabel({ source_type: 'image' })).toBe('Photo')
    expect(sourceLabel({ source_type: 'manual', source_originator: '  ' })).toBe('Manual')
    expect(sourceLabel({ source_type: 'file' })).toBe('File')
  })

  it('falls back to the hostname for an older web recipe, and to the kind when the URL is no use', () => {
    expect(sourceLabel({ source_type: 'web', source_url: 'https://www.seriouseats.com/pasta' })).toBe('seriouseats.com')
    expect(sourceLabel({ source_type: 'web', source_url: 'not a url' })).toBe('Web')
    expect(sourceLabel({ source_type: 'web' })).toBe('Web')
  })

  it('shows a type it does not know as it is', () => {
    expect(sourceLabel({ source_type: 'carrier-pigeon' })).toBe('carrier-pigeon')
    expect(sourceKindName(undefined)).toBe('Recipe')
  })
})

describe('sourceDescription', () => {
  it('names the kind and the originator, without repeating itself', () => {
    expect(sourceDescription({ source_type: 'email', source_originator: 'Serious Eats' })).toBe('Email: Serious Eats')
    expect(sourceDescription({ source_type: 'image' })).toBe('Photo')
  })
})
