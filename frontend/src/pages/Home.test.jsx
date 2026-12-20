/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-sonnet-5-5 | 2026-12-19
import { screen } from '@testing-library/react'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { getRecipes } from '../api/client'
import { renderWithProviders } from '../test/render'
import Home from './Home'

vi.mock('../api/client')
vi.mock('../components/RecipeCard', () => ({ default: ({ recipe }) => <div>{recipe.title}</div> }))

function renderHome() {
  return renderWithProviders(<Home />)
}

describe('Home', () => {
  beforeEach(() => vi.clearAllMocks())

  it('invites a first recipe only when there are none', async () => {
    getRecipes.mockResolvedValue([])
    renderHome()

    expect(await screen.findByRole('link', { name: /Add Your First Recipe/ })).toHaveAttribute('href', '/add')
  })

  it('offers a plain "Add a Recipe" once recipes exist', async () => {
    getRecipes.mockResolvedValue([{ id: 1, title: 'Soup' }])
    renderHome()

    expect(await screen.findByText('Soup')).toBeInTheDocument()
    expect(screen.getByRole('link', { name: /Add a Recipe/ })).toHaveAttribute('href', '/add')
    expect(screen.queryByText(/Add Your First Recipe/)).not.toBeInTheDocument()
  })

  it('does not flash "first recipe" while the list is still loading', () => {
    getRecipes.mockReturnValue(new Promise(() => {}))
    renderHome()

    expect(screen.getByRole('link', { name: /Add a Recipe/ })).toBeInTheDocument()
    expect(screen.queryByText(/Add Your First Recipe/)).not.toBeInTheDocument()
  })
})
