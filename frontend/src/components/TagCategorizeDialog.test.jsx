/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-opus-5-5 | 2026-11-14
import { screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import toast from 'react-hot-toast'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import {
  createTag, createTagCategory, getTagCategories, getTags, suggestTags, updateTag, updateTagCategory,
} from '../api/client'
import { renderWithProviders } from '../test/render'
import TagCategorizeDialog from './TagCategorizeDialog'

vi.mock('../api/client')
vi.mock('react-hot-toast', () => ({ default: { error: vi.fn(), success: vi.fn() } }))

const CATEGORIES = [
  { id: 1, name: 'Cuisine', slug: 'cuisine' },
  { id: 2, name: 'Course', slug: 'course' },
]
const TAGS = [
  { id: 10, name: 'Italian', slug: 'italian', category_id: 1 },
  { id: 11, name: 'Quick', slug: 'quick', category_id: null },
]
const RECIPE = { id: 5, title: 'Cacio e Pepe', description: null, ingredients: 'pecorino', tags: [] }

/** mutationFn gets (variables, context) in TanStack v5; assert on variables only. */
const createTagPayloads = () => createTag.mock.calls.map(([variables]) => variables)

function conflict(detail) {
  return Object.assign(new Error('409'), { response: { status: 409, data: { detail } } })
}

function renderDialog(props = {}) {
  const onSave = vi.fn().mockResolvedValue(undefined)
  renderWithProviders(
    <TagCategorizeDialog recipe={RECIPE} onSave={onSave} onClose={vi.fn()} {...props} />,
  )
  return { onSave }
}

describe('TagCategorizeDialog', () => {
  beforeEach(() => {
    getTagCategories.mockResolvedValue(CATEGORIES)
    getTags.mockResolvedValue(TAGS)
    suggestTags.mockResolvedValue({
      existing_tag_ids: [10],
      new_tags: [{ name: 'pasta dishes', category_name: 'course' }],
    })
    createTag.mockResolvedValue({ id: 12, name: 'Pasta Dishes', slug: 'pasta-dishes', category_id: 2 })
  })

  it('preselects suggested existing tags and offers suggested new ones', async () => {
    renderDialog()

    expect(await screen.findByRole('button', { name: 'Remove Italian' })).toBeInTheDocument()
    expect(screen.getByRole('button', { name: /Pasta Dishes/ })).toBeInTheDocument()
    expect(suggestTags).toHaveBeenCalledTimes(1)
  })

  it('creates a suggested tag by name only, resolving its category case-insensitively', async () => {
    const user = userEvent.setup()
    renderDialog()

    await user.click(await screen.findByRole('button', { name: /Pasta Dishes/ }))

    await waitFor(() => expect(createTagPayloads()).toEqual([{ name: 'Pasta Dishes', category_id: 2 }]))
    await waitFor(() => expect(screen.queryByRole('button', { name: /Pasta Dishes/ })).not.toBeInTheDocument())
  })

  it('shows the server message and keeps the suggestion when creating fails', async () => {
    createTag.mockRejectedValue(conflict('A tag with this name already exists in that category'))
    const user = userEvent.setup()
    renderDialog()

    await user.click(await screen.findByRole('button', { name: /Pasta Dishes/ }))

    await waitFor(() => expect(toast.error).toHaveBeenCalledWith(
      'A tag with this name already exists in that category',
    ))
    expect(screen.getByRole('button', { name: /Pasta Dishes/ })).toBeEnabled()
  })

  it('adds a custom tag in the chosen category and clears the input', async () => {
    const user = userEvent.setup()
    renderDialog()
    const input = screen.getByPlaceholderText('Tag name…')

    await user.type(input, 'salt and pepper')
    await user.selectOptions(screen.getByRole('combobox'), 'Cuisine')
    await user.click(screen.getByRole('button', { name: 'Add' }))

    await waitFor(() => expect(createTagPayloads()).toEqual([{ name: 'Salt and Pepper', category_id: 1 }]))
    await waitFor(() => expect(input).toHaveValue(''))
  })

  it('keeps the typed custom tag name when creating fails', async () => {
    createTag.mockRejectedValue(conflict('A tag with this name already exists in that category'))
    const user = userEvent.setup()
    renderDialog()
    const input = screen.getByPlaceholderText('Tag name…')

    await user.type(input, 'Quick{Enter}')

    await waitFor(() => expect(toast.error).toHaveBeenCalled())
    expect(input).toHaveValue('Quick')
  })

  // ai: claude-sonnet-5-5 | 2026-12-20
  it('creates a category and chooses it for the next custom tag', async () => {
    createTagCategory.mockResolvedValue({ id: 3, name: 'Diet', slug: 'diet' })
    getTagCategories.mockResolvedValueOnce(CATEGORIES).mockResolvedValue([...CATEGORIES, { id: 3, name: 'Diet', slug: 'diet' }])
    const user = userEvent.setup()
    renderDialog()

    await user.type(await screen.findByLabelText('New category name'), 'diet{Enter}')

    await waitFor(() => expect(createTagCategory.mock.calls.map(([variables]) => variables)).toEqual([{ name: 'Diet' }]))
    await waitFor(() => expect(screen.getByRole('combobox')).toHaveValue('3'))
    expect(screen.getByLabelText('New category name')).toHaveValue('')
  })

  it('shows the server message when a category cannot be created', async () => {
    createTagCategory.mockRejectedValue(conflict('A category with this name already exists'))
    const user = userEvent.setup()
    renderDialog()

    await user.type(await screen.findByLabelText('New category name'), 'Cuisine')
    await user.click(screen.getByRole('button', { name: /Add category/ }))

    await waitFor(() => expect(toast.error).toHaveBeenCalledWith('A category with this name already exists'))
    expect(screen.getByLabelText('New category name')).toHaveValue('Cuisine')
  })

  it('renames a tag and moves it to another category in edit mode, without selecting it', async () => {
    updateTag.mockResolvedValue({ id: 10, name: 'Italian Food', slug: 'italian-food', category_id: 2 })
    const user = userEvent.setup()
    renderDialog()

    await user.click(await screen.findByRole('button', { name: /Edit tags/ }))
    await user.click(screen.getByRole('button', { name: 'Edit Quick' }))
    const name = screen.getByLabelText('Name of Quick')
    await user.clear(name)
    await user.type(name, 'very quick')
    await user.selectOptions(screen.getByLabelText('Category of Quick'), 'Course')
    await user.click(screen.getByRole('button', { name: 'Save Quick' }))

    await waitFor(() => expect(updateTag).toHaveBeenCalledTimes(1))
    expect(updateTag.mock.calls[0].slice(0, 2)).toEqual([11, { name: 'Very Quick', category_id: 2 }])
    expect(screen.queryByRole('button', { name: 'Remove Quick' })).not.toBeInTheDocument()
  })

  it('only offers Save in the tag editor once something has changed, and Cancel closes it', async () => {
    const user = userEvent.setup()
    renderDialog()

    await user.click(await screen.findByRole('button', { name: /Edit tags/ }))
    await user.click(screen.getByRole('button', { name: 'Edit Quick' }))
    expect(screen.getByRole('button', { name: 'Save Quick' })).toBeDisabled()
    await user.click(screen.getByRole('button', { name: 'Cancel editing Quick' }))

    expect(screen.queryByLabelText('Name of Quick')).not.toBeInTheDocument()
    expect(updateTag).not.toHaveBeenCalled()
  })

  it('keeps the editor open and shows the server message when a tag edit is refused', async () => {
    updateTag.mockRejectedValue(conflict('A tag with this name already exists in that category'))
    const user = userEvent.setup()
    renderDialog()

    await user.click(await screen.findByRole('button', { name: /Edit tags/ }))
    await user.click(screen.getByRole('button', { name: 'Edit Quick' }))
    await user.type(screen.getByLabelText('Name of Quick'), 'er')
    await user.click(screen.getByRole('button', { name: 'Save Quick' }))

    await waitFor(() => expect(toast.error).toHaveBeenCalledWith('A tag with this name already exists in that category'))
    expect(screen.getByLabelText('Name of Quick')).toHaveValue('Quicker')
  })

  it('renames a category in edit mode', async () => {
    updateTagCategory.mockResolvedValue({ id: 1, name: 'World Cuisine', slug: 'world-cuisine' })
    const user = userEvent.setup()
    renderDialog()

    await user.click(await screen.findByRole('button', { name: /Edit tags/ }))
    await user.click(screen.getByRole('button', { name: 'Rename category Cuisine' }))
    const name = screen.getByLabelText('Name of category Cuisine')
    await user.clear(name)
    await user.type(name, 'world cuisine')
    await user.click(screen.getByRole('button', { name: 'Save category Cuisine' }))

    await waitFor(() => expect(updateTagCategory).toHaveBeenCalledTimes(1))
    expect(updateTagCategory.mock.calls[0].slice(0, 2)).toEqual([1, { name: 'World Cuisine' }])
  })

  it('goes back to choosing tags when edit mode is turned off', async () => {
    const user = userEvent.setup()
    renderDialog()

    await user.click(await screen.findByRole('button', { name: /Edit tags/ }))
    await user.click(screen.getByRole('button', { name: /Done editing/ }))
    await user.click(screen.getByRole('button', { name: 'Quick' }))

    expect(screen.getByRole('button', { name: 'Remove Quick' })).toBeInTheDocument()
  })

  it('saves the selected tag ids', async () => {
    const user = userEvent.setup()
    const { onSave } = renderDialog()
    await screen.findByRole('button', { name: 'Remove Italian' })

    await user.click(screen.getByRole('button', { name: 'Quick' }))
    await user.click(screen.getByRole('button', { name: 'Save Tags' }))

    expect(onSave).toHaveBeenCalledWith([10, 11])
  })

  it('still works when suggestions fail', async () => {
    suggestTags.mockRejectedValue(new Error('down'))
    renderDialog()

    expect(await screen.findByRole('button', { name: 'Italian' })).toBeInTheDocument()
    await waitFor(() => expect(screen.queryByText(/Getting AI tag suggestions/)).not.toBeInTheDocument())
    expect(screen.getByText('No tags selected yet')).toBeInTheDocument()
  })
})
