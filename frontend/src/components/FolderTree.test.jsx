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
  const onChoose = vi.fn()
  const view = render(<FolderTree folders={folders} labels={labels} ignoredLabels={ignoredLabels} onChoose={onChoose} />)
  return { onChoose, ...view }
}

const MANY = Array.from({ length: 30 }, (_, index) => folder(`Folder ${String(index).padStart(2, '0')}/Sub`, 1))

describe('FolderTree', () => {
  it('shows each folder with its email count and nests sublabels under their parent', () => {
    setup([folder('Cooking', 1200), folder('Cooking/Italian', 34), folder('Newsletters', 5)])

    const tree = screen.getByRole('tree', { name: 'Gmail folders' })
    expect(within(tree).getAllByRole('treeitem')).toHaveLength(3)
    expect(screen.getByText('1,200')).toBeInTheDocument()
    expect(screen.getByText('34')).toBeInTheDocument()
    const cooking = within(tree).getAllByRole('treeitem')[0]
    expect(within(cooking).getByText('Cooking', { selector: 'span[title="Cooking"]' })).toBeInTheDocument()
    expect(cooking).toHaveAttribute('aria-expanded', 'true')
    expect(within(cooking).getByText('Italian')).toBeInTheDocument()
  })

  it('collapses and expands a folder with a click', async () => {
    const user = userEvent.setup()
    setup([folder('Cooking'), folder('Cooking/Italian')])

    await user.click(screen.getByRole('button', { name: 'Collapse Cooking' }))
    expect(screen.queryByText('Italian')).not.toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: 'Expand Cooking' }))
    expect(screen.getByText('Italian')).toBeInTheDocument()
  })

  it('starts closed for a big mailbox, open to anything already chosen, with expand all and collapse all', async () => {
    const user = userEvent.setup()
    setup(MANY, { labels: ['Folder 07/Sub'] })

    expect(screen.queryByText('Sub', { selector: 'span' })).toBeInTheDocument()
    expect(screen.getAllByText('Sub')).toHaveLength(1)
    expect(screen.getByRole('button', { name: 'Collapse Folder 07' })).toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: 'Expand all' }))
    expect(screen.getAllByText('Sub')).toHaveLength(30)

    await user.click(screen.getByRole('button', { name: 'Collapse all' }))
    expect(screen.queryAllByText('Sub')).toHaveLength(0)
  })

  it('shows a parent that has no Gmail label of its own, and a choice on it works', async () => {
    const user = userEvent.setup()
    const { onChoose } = setup([folder('Recipes/Soups', 8)])

    expect(screen.getByText('Recipes')).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: 'Scan Recipes' }))

    expect(onChoose).toHaveBeenCalledWith('Recipes', 'scan')
  })

  it('reports a click, and a click on a chosen folder clears it', async () => {
    const user = userEvent.setup()
    const { onChoose } = setup([folder('Cooking'), folder('Work')], { labels: ['Cooking'], ignoredLabels: ['Work'] })

    await user.click(screen.getByRole('button', { name: 'Scan Cooking' }))
    expect(onChoose).toHaveBeenLastCalledWith('Cooking', null)
    await user.click(screen.getByRole('button', { name: 'Ignore Cooking' }))
    expect(onChoose).toHaveBeenLastCalledWith('Cooking', 'ignore')
    await user.click(screen.getByRole('button', { name: 'Ignore Work' }))
    expect(onChoose).toHaveBeenLastCalledWith('Work', null)
  })

  it('totals what the choices cover, and says so when nothing is chosen', () => {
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
