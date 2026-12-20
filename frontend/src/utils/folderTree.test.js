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
import { buildFolderTree, effectiveState, filterTree, parentPaths, pathNames, scanSummary } from './folderTree'

const folder = (name, messages = 0) => ({ id: `id-${name}`, name, messages })

describe('pathNames', () => {
  it('lists every ancestor, then the folder itself', () => {
    expect(pathNames('Cooking/Italian/Pasta')).toEqual(['Cooking', 'Cooking/Italian', 'Cooking/Italian/Pasta'])
    expect(pathNames('Dinner')).toEqual(['Dinner'])
  })
})

describe('effectiveState', () => {
  it('lets a choice reach the sublabels, and ignoring beat scanning', () => {
    expect(effectiveState('Cooking', ['Cooking'], [])).toEqual({ kind: 'scan', via: null })
    expect(effectiveState('Cooking/Italian', ['Cooking'], [])).toEqual({ kind: 'scan', via: 'Cooking' })
    expect(effectiveState('Cooking/Italian', ['Cooking'], ['Cooking/Italian'])).toEqual({ kind: 'ignore', via: null })
    expect(effectiveState('Cooking/Italian', ['Cooking/Italian'], ['Cooking'])).toEqual({ kind: 'ignore', via: 'Cooking' })
    expect(effectiveState('Newsletters', ['Cooking'], [])).toBeNull()
  })

  it('does not mistake a longer name for a sublabel', () => {
    expect(effectiveState('Cooking2', ['Cooking'], [])).toBeNull()
  })
})

describe('buildFolderTree', () => {
  it('nests sublabels under their parent, in name order ignoring case', () => {
    const tree = buildFolderTree([folder('dinner'), folder('Cooking/Italian'), folder('Cooking'), folder('Cooking/asian')])

    expect(tree.map(node => node.path)).toEqual(['Cooking', 'dinner'])
    expect(tree[0].children.map(node => node.label)).toEqual(['asian', 'Italian'])
    expect(tree[0].folder.name).toBe('Cooking')
  })

  it('makes a parent node for a sublabel whose parent label does not exist', () => {
    const tree = buildFolderTree([folder('Recipes/Soups/Winter')])

    expect(tree).toHaveLength(1)
    expect(tree[0]).toMatchObject({ path: 'Recipes', folder: null })
    expect(tree[0].children[0]).toMatchObject({ path: 'Recipes/Soups', folder: null })
    expect(tree[0].children[0].children[0]).toMatchObject({ path: 'Recipes/Soups/Winter', label: 'Winter' })
    expect(tree[0].children[0].children[0].folder.name).toBe('Recipes/Soups/Winter')
  })

  it('is empty for no folders', () => {
    expect(buildFolderTree([])).toEqual([])
  })

  it('lists the nodes that have children', () => {
    const tree = buildFolderTree([folder('A/B/C'), folder('D')])
    expect(parentPaths(tree)).toEqual(['A', 'A/B'])
  })
})

describe('filterTree', () => {
  const tree = buildFolderTree([folder('Cooking/Italian'), folder('Cooking/Baking'), folder('Travel/Italy'), folder('Work')])

  it('keeps a match with the folders leading to it, and drops the rest', () => {
    const shown = filterTree(tree, 'ital')

    expect(shown.map(node => node.path)).toEqual(['Cooking', 'Travel'])
    expect(shown[0].children.map(node => node.path)).toEqual(['Cooking/Italian'])
    expect(shown[1].children.map(node => node.path)).toEqual(['Travel/Italy'])
  })

  it('keeps all the sublabels of a folder that matches itself', () => {
    const shown = filterTree(tree, 'cooking')
    expect(shown[0].children).toHaveLength(2)
  })

  it('returns the tree untouched for blank text, and nothing for no match', () => {
    expect(filterTree(tree, '   ')).toBe(tree)
    expect(filterTree(tree, 'zzz')).toEqual([])
  })
})

describe('scanSummary', () => {
  const folders = [folder('Cooking', 10), folder('Cooking/Italian', 5), folder('Cooking/Old', 100), folder('Work', 7), { id: 'x', name: 'Mystery', messages: null }]

  it('adds up the scanned folders, sublabels included, and leaves out ignored ones', () => {
    expect(scanSummary(folders, ['Cooking'], ['Cooking/Old'])).toEqual({ scannedFolders: 2, emails: 15, unknown: 0 })
  })

  it('counts a scanned folder Gmail gave no count for as unknown, not as zero', () => {
    expect(scanSummary(folders, ['Cooking/Italian', 'Mystery'], [])).toEqual({ scannedFolders: 2, emails: 5, unknown: 1 })
  })

  it('is empty when nothing is chosen', () => {
    expect(scanSummary(folders, [], [])).toEqual({ scannedFolders: 0, emails: 0, unknown: 0 })
  })
})
