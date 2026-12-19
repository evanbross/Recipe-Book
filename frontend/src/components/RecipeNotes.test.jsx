/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-5 | 2026-12-19
import { screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import toast from 'react-hot-toast'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { updateRecipe } from '../api/client'
import { renderWithProviders } from '../test/render'
import RecipeNotes from './RecipeNotes'

vi.mock('../api/client')
vi.mock('react-hot-toast', () => ({ default: { error: vi.fn(), success: vi.fn() } }))

describe('RecipeNotes', () => {
  beforeEach(() => {
    updateRecipe.mockReset()
    updateRecipe.mockResolvedValue({})
  })

  it('shows the saved note as written, line breaks and all', () => {
    renderWithProviders(<RecipeNotes recipe={{ id: 4, notes: "Grandma's recipe.\nUse less vinegar." }} />)

    const note = screen.getByText(/Grandma's recipe\./)
    expect(note.textContent).toBe("Grandma's recipe.\nUse less vinegar.")
    expect(screen.getByRole('button', { name: /Edit notes/ })).toBeInTheDocument()
  })

  it('adds a first note and saves it for that recipe', async () => {
    const user = userEvent.setup()
    renderWithProviders(<RecipeNotes recipe={{ id: 4, notes: null }} />)

    await user.click(screen.getByRole('button', { name: /Add a note/ }))
    expect(screen.getByRole('button', { name: 'Save notes' })).toBeDisabled()
    await user.type(screen.getByLabelText('Note text'), '  Add a pinch of MSG.  ')
    await user.click(screen.getByRole('button', { name: 'Save notes' }))

    await waitFor(() => expect(updateRecipe).toHaveBeenCalledWith(4, { notes: 'Add a pinch of MSG.' }))
    await waitFor(() => expect(screen.queryByLabelText('Note text')).not.toBeInTheDocument())
  })

  it('edits a note starting from what is saved, and clearing it saves none', async () => {
    const user = userEvent.setup()
    renderWithProviders(<RecipeNotes recipe={{ id: 4, notes: 'Use less vinegar.' }} />)

    await user.click(screen.getByRole('button', { name: /Edit notes/ }))
    const box = screen.getByLabelText('Note text')
    expect(box).toHaveValue('Use less vinegar.')
    await user.clear(box)
    await user.click(screen.getByRole('button', { name: 'Save notes' }))

    await waitFor(() => expect(updateRecipe).toHaveBeenCalledWith(4, { notes: null }))
  })

  it('leaves the note alone on cancel and on Escape', async () => {
    const user = userEvent.setup()
    renderWithProviders(<RecipeNotes recipe={{ id: 4, notes: 'Keep me' }} />)

    await user.click(screen.getByRole('button', { name: /Edit notes/ }))
    await user.type(screen.getByLabelText('Note text'), ' and more')
    await user.click(screen.getByRole('button', { name: 'Cancel' }))
    expect(screen.getByText('Keep me')).toBeInTheDocument()

    await user.click(screen.getByRole('button', { name: /Edit notes/ }))
    await user.type(screen.getByLabelText('Note text'), '{Escape}')
    expect(screen.queryByLabelText('Note text')).not.toBeInTheDocument()
    expect(updateRecipe).not.toHaveBeenCalled()
  })

  it('stays open with the text intact and says so when saving fails', async () => {
    updateRecipe.mockRejectedValue({ response: { data: { detail: 'Recipe not found' } } })
    const user = userEvent.setup()
    renderWithProviders(<RecipeNotes recipe={{ id: 4, notes: null }} />)

    await user.click(screen.getByRole('button', { name: /Add a note/ }))
    await user.type(screen.getByLabelText('Note text'), 'Less salt')
    await user.click(screen.getByRole('button', { name: 'Save notes' }))

    await waitFor(() => expect(toast.error).toHaveBeenCalledWith('Recipe not found'))
    expect(screen.getByLabelText('Note text')).toHaveValue('Less salt')
  })
})
