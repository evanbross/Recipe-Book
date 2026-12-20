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
import { buildFolderTree, checkState, effectiveState, filterTree, parentPaths, pathNames, scanSummary, setFolderChecked } from './folderTree'

const folder = (name, messages = 0) => ({ id: `id-${name}`, name, messages })

describe('pathNames', () => {
  it('lists every ancestor, then the folder itself', () => {
    expect(pathNames('Cooking/Italian/Pasta')).toEqual(['Cooking', 'Cooking/Italian', 'Cooking/Italian/Pasta'])
    expect(pathNames('Dinner')).toEqual(['Dinner'])
  })
})

describe('effectiveState', () => {
  it('lets a choice reach the sublabels', () => {
    expect(effectiveState('Cooking', ['Cooking'], [])).toEqual({ kind: 'scan', via: null })
    expect(effectiveState('Cooking/Italian', ['Cooking'], [])).toEqual({ kind: 'scan', via: 'Cooking' })
    expect(effectiveState('Newsletters', ['Cooking'], [])).toBeNull()
  })

  it('lets the nearest choice decide, in either direction', () => {
    expect(effectiveState('Cooking/Old', ['Cooking'], ['Cooking/Old'])).toEqual({ kind: 'ignore', via: null })
    expect(effectiveState('Cooking/Old/2019', ['Cooking'], ['Cooking/Old'])).toEqual({ kind: 'ignore', via: 'Cooking/Old' })
    expect(effectiveState('Cooking/Old/Keep', ['Cooking', 'Cooking/Old/Keep'], ['Cooking/Old'])).toEqual({ kind: 'scan', via: null })
    expect(effectiveState('Cooking/Italian', ['Cooking/Italian'], ['Cooking'])).toEqual({ kind: 'scan', via: null })
    expect(effectiveState('Cooking/French', ['Cooking/Italian'], ['Cooking'])).toEqual({ kind: 'ignore', via: 'Cooking' })
  })

  it('treats a name chosen both ways as ignored, and does not mistake a longer name for a sublabel', () => {
    expect(effectiveState('Cooking', ['Cooking'], ['Cooking'])).toEqual({ kind: 'ignore', via: null })
    expect(effectiveState('Cooking2', ['Cooking'], [])).toBeNull()
  })
})

describe('setFolderChecked', () => {
  it('ticking a folder adds one scan choice for it and everything below', () => {
    expect(setFolderChecked([], [], 'Cooking', true)).toEqual({ labels: ['Cooking'], ignoredLabels: [] })
  })

  it('ticking a folder drops the choices already made below it, since it now covers them', () => {
    const next = setFolderChecked(['Cooking/Italian'], ['Cooking/Old'], 'Cooking', true)
    expect(next).toEqual({ labels: ['Cooking'], ignoredLabels: [] })
  })

  it('unticking a subfolder of a ticked folder adds an ignore choice, and ticking it again removes it', () => {
    const left = setFolderChecked(['Cooking'], [], 'Cooking/Old', false)
    expect(left).toEqual({ labels: ['Cooking'], ignoredLabels: ['Cooking/Old'] })

    expect(setFolderChecked(left.labels, left.ignoredLabels, 'Cooking/Old', true)).toEqual({ labels: ['Cooking'], ignoredLabels: [] })
  })

  it('puts a deeper folder back inside an unticked one with its own scan choice', () => {
    const left = setFolderChecked(['Cooking'], ['Cooking/Old'], 'Cooking/Old/Keep', true)

    expect(left).toEqual({ labels: ['Cooking', 'Cooking/Old/Keep'], ignoredLabels: ['Cooking/Old'] })
    expect(effectiveState('Cooking/Old/Keep', left.labels, left.ignoredLabels)?.kind).toBe('scan')
    expect(effectiveState('Cooking/Old/Other', left.labels, left.ignoredLabels)?.kind).toBe('ignore')
  })

  it('unticking a ticked top folder clears everything below it', () => {
    const next = setFolderChecked(['Cooking', 'Cooking/Old/Keep'], ['Cooking/Old'], 'Cooking', false)
    expect(next).toEqual({ labels: [], ignoredLabels: [] })
  })

  it('unticking a folder that was never ticked, or ticking one under an ignored parent, behaves', () => {
    expect(setFolderChecked([], [], 'Work', false)).toEqual({ labels: [], ignoredLabels: [] })
    expect(setFolderChecked(['Cooking'], ['Cooking/Old'], 'Cooking/Old/Keep', false)).toEqual({ labels: ['Cooking'], ignoredLabels: ['Cooking/Old'] })
  })

  it('does not touch a folder that only shares a name prefix, and does not change the lists it was given', () => {
    const labels = ['Cooking2', 'Cooking/Italian']
    const ignored = ['Cooking/Old']
    const next = setFolderChecked(labels, ignored, 'Cooking', true)

    expect(next.labels).toEqual(['Cooking2', 'Cooking'])
    expect(labels).toEqual(['Cooking2', 'Cooking/Italian'])
    expect(ignored).toEqual(['Cooking/Old'])
  })

  it('always leaves the folders looking the way the click said', () => {
    const tree = buildFolderTree(['Cooking', 'Cooking/Old', 'Cooking/Old/Keep', 'Cooking/Italian', 'Work'].map(name => folder(name)))
    const [cooking, work] = tree
    let state = { labels: [], ignoredLabels: [] }
    const click = (name, checked) => { state = setFolderChecked(state.labels, state.ignoredLabels, name, checked) }
    const looks = (node) => checkState(node, state.labels, state.ignoredLabels)

    click('Cooking', true)
    expect([looks(cooking), looks(work)]).toEqual(['checked', 'unchecked'])
    click('Cooking/Old', false)
    expect(looks(cooking)).toBe('mixed')
    click('Cooking/Old/Keep', true)
    expect(looks(cooking.children.find(node => node.label === 'Old'))).toBe('mixed')
    click('Cooking/Old', true)
    expect(looks(cooking)).toBe('checked')
    click('Cooking', false)
    expect(state).toEqual({ labels: [], ignoredLabels: [] })
  })
})

describe('checkState', () => {
  const tree = buildFolderTree([folder('Cooking'), folder('Cooking/Italian'), folder('Cooking/Old'), folder('Work')])

  it('is checked when the folder and all below are scanned, unchecked when none is, and mixed otherwise', () => {
    const [cooking, work] = tree
    expect(checkState(cooking, ['Cooking'], [])).toBe('checked')
    expect(checkState(work, ['Cooking'], [])).toBe('unchecked')
    expect(checkState(cooking, ['Cooking'], ['Cooking/Old'])).toBe('mixed')
    expect(checkState(cooking, ['Cooking/Italian'], [])).toBe('mixed')
    expect(checkState(cooking.children[0], ['Cooking'], ['Cooking/Old'])).toBe('checked')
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
