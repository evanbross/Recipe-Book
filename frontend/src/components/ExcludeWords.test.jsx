/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-6 | 2026-12-28
import { screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { getExcludeWords, saveExcludeWords } from '../api/client'
import { renderWithProviders } from '../test/render'
import ExcludeWords from './ExcludeWords'

vi.mock('../api/client')

beforeEach(() => {
  vi.resetAllMocks()
  getExcludeWords.mockResolvedValue(['mushroom'])
  saveExcludeWords.mockImplementation(async words => words)
})

describe('ExcludeWords', () => {
  it('adds several words at once and removes one', async () => {
    const onSaved = vi.fn()
    const user = userEvent.setup()
    renderWithProviders(<ExcludeWords onSaved={onSaved} />)

    await user.type(await screen.findByLabelText('Leave out titles with'), 'broccoli, okra{Enter}')
    await waitFor(() => expect(saveExcludeWords).toHaveBeenLastCalledWith(['mushroom', 'broccoli', 'okra']))
    await user.click(await screen.findByRole('button', { name: 'Stop excluding mushroom' }))

    await waitFor(() => expect(saveExcludeWords).toHaveBeenLastCalledWith(['broccoli', 'okra']))
    expect(onSaved).toHaveBeenCalledTimes(2)
  })

  it('shows nothing where the backend has no list', async () => {
    getExcludeWords.mockRejectedValue({ response: { status: 404 } })
    const { container } = renderWithProviders(<ExcludeWords />)

    await waitFor(() => expect(getExcludeWords).toHaveBeenCalled())
    expect(container).toBeEmptyDOMElement()
  })
})
