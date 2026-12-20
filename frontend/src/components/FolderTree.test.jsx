/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-5 | 2026-12-19
import { render, screen, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { describe, expect, it, vi } from 'vitest'
import FolderTree from './FolderTree'

const folder = (name, messages = 10) => ({ id: `id-${name}`, name, messages })

function setup(folders, { labels = [], ignoredLabels = [] } = {}) {
  const onSetChecked = vi.fn()
  const view = render(<FolderTree folders={folders} labels={labels} ignoredLabels={ignoredLabels} onSetChecked={onSetChecked} />)
  return { onSetChecked, ...view }
}

const MANY = Array.from({ length: 30 }, (_, index) => folder(`Folder ${String(index).padStart(2, '0')}/Sub`, 1))

describe('FolderTree', () => {
  it('shows each folder with a checkbox and its email count, sublabels nested under their parent', () => {
    setup([folder('Cooking', 1200), folder('Cooking/Italian', 34), folder('Newsletters', 5)])

    const tree = screen.getByRole('tree', { name: 'Gmail folders' })
    expect(within(tree).getAllByRole('treeitem')).toHaveLength(3)
    expect(screen.getAllByRole('checkbox')).toHaveLength(3)
    expect(screen.getByText('1,200')).toBeInTheDocument()
    expect(screen.getByText('34')).toBeInTheDocument()
    const cooking = within(tree).getAllByRole('treeitem')[0]
    expect(cooking).toHaveAttribute('aria-expanded', 'true')
    expect(within(cooking).getByRole('checkbox', { name: 'Cooking/Italian' })).toBeInTheDocument()
  })

  it('ticks a folder, and everything under it, when it is chosen', () => {
    setup([folder('Cooking'), folder('Cooking/Italian'), folder('Work')], { labels: ['Cooking'] })

    expect(screen.getByRole('checkbox', { name: 'Cooking' })).toBeChecked()
    expect(screen.getByRole('checkbox', { name: 'Cooking/Italian' })).toBeChecked()
    expect(screen.getByRole('checkbox', { name: 'Work' })).not.toBeChecked()
  })

  it('shows a ticked folder with an unticked subfolder as partly ticked, and the subfolder as unticked', () => {
    setup([folder('Cooking'), folder('Cooking/Italian'), folder('Cooking/Old')], { labels: ['Cooking'], ignoredLabels: ['Cooking/Old'] })

    const cooking = screen.getByRole('checkbox', { name: 'Cooking' })
    expect(cooking).not.toBeChecked()
    expect(cooking.indeterminate).toBe(true)
    expect(screen.getByRole('checkbox', { name: 'Cooking/Italian' })).toBeChecked()
    expect(screen.getByRole('checkbox', { name: 'Cooking/Old' })).not.toBeChecked()
  })

  it('reports a click: ticks an unticked folder, unticks a ticked one, and ticks all of a partly ticked one', async () => {
    const user = userEvent.setup()
    const { onSetChecked } = setup(
      [folder('Cooking'), folder('Cooking/Old'), folder('Work'), folder('Home')],
      { labels: ['Cooking', 'Home'], ignoredLabels: ['Cooking/Old'] },
    )

    await user.click(screen.getByRole('checkbox', { name: 'Work' }))
    expect(onSetChecked).toHaveBeenLastCalledWith('Work', true)
    await user.click(screen.getByRole('checkbox', { name: 'Home' }))
    expect(onSetChecked).toHaveBeenLastCalledWith('Home', false)
    await user.click(screen.getByRole('checkbox', { name: 'Cooking' }))
    expect(onSetChecked).toHaveBeenLastCalledWith('Cooking', true)
  })

  it('collapses and expands a folder, keeping its checkbox state', async () => {
    const user = userEvent.setup()
    setup([folder('Cooking'), folder('Cooking/Italian')], { labels: ['Cooking'] })

    await user.click(screen.getByRole('button', { name: 'Collapse Cooking' }))
    expect(screen.queryByRole('checkbox', { name: 'Cooking/Italian' })).not.toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: 'Expand Cooking' }))
    expect(screen.getByRole('checkbox', { name: 'Cooking/Italian' })).toBeChecked()
  })

  it('starts closed for a big mailbox, open to anything already chosen, with expand all and collapse all', async () => {
    const user = userEvent.setup()
    setup(MANY, { labels: ['Folder 07/Sub'] })

    expect(screen.getAllByText('Sub')).toHaveLength(1)
    expect(screen.getByRole('button', { name: 'Collapse Folder 07' })).toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: 'Expand all' }))
    expect(screen.getAllByText('Sub')).toHaveLength(30)

    await user.click(screen.getByRole('button', { name: 'Collapse all' }))
    expect(screen.queryAllByText('Sub')).toHaveLength(0)
  })

  it('shows a parent that has no Gmail label of its own, and it can be ticked', async () => {
    const user = userEvent.setup()
    const { onSetChecked } = setup([folder('Recipes/Soups', 8)])

    await user.click(screen.getByRole('checkbox', { name: 'Recipes' }))

    expect(onSetChecked).toHaveBeenCalledWith('Recipes', true)
  })

  it('totals what the ticks cover, and says so when nothing is ticked', () => {
    const folders = [folder('Cooking', 1000), folder('Cooking/Italian', 200), folder('Cooking/Old', 50), { id: 'x', name: 'Mystery', messages: null }]

    const { unmount } = setup(folders)
    expect(screen.getByRole('status')).toHaveTextContent('No folders chosen to scan yet.')
    unmount()

    setup(folders, { labels: ['Cooking', 'Mystery'], ignoredLabels: ['Cooking/Old'] })
    expect(screen.getByRole('status')).toHaveTextContent('Scanning 3 folders, about 1,200 emails (1 without a count).')
  })

  it('filters to the matching folders and the way down to them, and says when nothing matches', async () => {
    const user = userEvent.setup()
    setup(MANY)

    await user.type(screen.getByLabelText('Find a folder'), 'folder 12')
    expect(screen.getAllByRole('treeitem')).toHaveLength(2)
    expect(screen.getByText('Folder 12')).toBeInTheDocument()
    expect(screen.getByText('Sub')).toBeInTheDocument()

    await user.clear(screen.getByLabelText('Find a folder'))
    await user.type(screen.getByLabelText('Find a folder'), 'zzz')
    expect(screen.queryByRole('tree')).not.toBeInTheDocument()
    expect(screen.getByText(/No folder matches/)).toBeInTheDocument()
  })
})
