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
import { addSourceAlias, deleteSourceAlias, getRecipeSources, getSourceAliases } from '../api/client'
import { renderWithProviders } from '../test/render'
import SourceAliases from './SourceAliases'

vi.mock('../api/client')

beforeEach(() => {
  vi.resetAllMocks()
  getSourceAliases.mockResolvedValue([{ id: 3, alias: 'jeff phillips', source: 'Smoking Meat' }])
  getRecipeSources.mockResolvedValue(['Serious Eats'])
  addSourceAlias.mockResolvedValue({ id: 4, alias: 'J. Kenji Lopez-Alt', source: 'Serious Eats', renamed: 2 })
  deleteSourceAlias.mockResolvedValue({})
})

describe('SourceAliases', () => {
  it('adds an alias, then clears the form', async () => {
    const user = userEvent.setup()
    renderWithProviders(<SourceAliases />)

    await user.type(screen.getByLabelText('Name'), ' J. Kenji Lopez-Alt ')
    await user.type(screen.getByLabelText('Is really'), 'seriouseats.com{Enter}')

    await waitFor(() => expect(addSourceAlias.mock.calls[0][0]).toEqual({ alias: 'J. Kenji Lopez-Alt', source: 'seriouseats.com' }))
    await waitFor(() => expect(screen.getByLabelText('Name')).toHaveValue(''))
  })

  it('lists the aliases and removes one', async () => {
    const user = userEvent.setup()
    renderWithProviders(<SourceAliases />)

    await user.click(await screen.findByRole('button', { name: 'Remove alias jeff phillips' }))

    await waitFor(() => expect(deleteSourceAlias.mock.calls[0][0]).toBe(3))
  })
})
