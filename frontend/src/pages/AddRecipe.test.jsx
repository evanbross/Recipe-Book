/*!
 * Copyright (c) 2026 ZombieTech LLC. All rights reserved.
 *
 * SPDX-License-Identifier: PolyForm-Strict-1.0.0
 * See LICENSE in the project root for the full terms.
 *
 * Licensing inquiries: license@zombietech.biz
 */
// ai: claude-opus-5-5 | 2026-11-14
// ai: claude-sonnet-5-5 | 2026-12-20
import { screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { beforeEach, describe, expect, it, vi } from 'vitest'
import { captureFromUrl, scanForLinks } from '../api/client'
import { renderWithProviders } from '../test/render'
import AddRecipe from './AddRecipe'

vi.mock('../api/client')
vi.mock('react-hot-toast', () => ({ default: { error: vi.fn(), success: vi.fn() } }))

const link = (path, title, extra = {}) => ({
  url: `https://blog.example${path}`, title, same_origin: true, likely_recipe: true, already_have: false, ...extra,
})

const PAGE = {
  total: 4,
  source_url: 'https://blog.example/recipes/',
  links: [
    link('/recipes/soup', 'Lentil Soup'),
    link('/recipes/pie', 'Apple Pie', { already_have: true }),
    link('/about', 'About', { likely_recipe: false }),
    { ...link('/x', 'Elsewhere', { likely_recipe: false }), url: 'https://other.example/x', same_origin: false },
  ],
}

async function scanTheIndexPage(user, page = PAGE) {
  scanForLinks.mockResolvedValue(page)
  renderWithProviders(<AddRecipe />)
  await user.click(screen.getByRole('button', { name: /bulk import/i }))
  await user.type(screen.getByPlaceholderText(/sausage-making-recipes/), 'https://blog.example/recipes/')
  await user.click(screen.getByRole('button', { name: 'Find Recipe Links' }))
  await screen.findByText(/recipe links shown|links shown/)
}

describe('AddRecipe bulk import of an index page', () => {
  beforeEach(() => {
    vi.clearAllMocks()
  })

  it('shows the probable recipe links, marks the ones already in the book and ticks only the new ones', async () => {
    const user = userEvent.setup()
    await scanTheIndexPage(user)

    expect(screen.getByText('Lentil Soup')).toBeInTheDocument()
    expect(screen.getByText('Apple Pie')).toBeInTheDocument()
    expect(screen.getByText('in your book')).toBeInTheDocument()
    expect(screen.queryByText('About')).not.toBeInTheDocument()
    expect(screen.queryByText('Elsewhere')).not.toBeInTheDocument()
    expect(screen.getByText(/2 recipe links shown \(2 other links hidden\)/)).toBeInTheDocument()
    expect(screen.getByText('1 of 2 selected')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Capture 1 Recipe' })).toBeEnabled()
  })

  it('reveals every link on request, and captures only the ticked links that are on screen', async () => {
    const user = userEvent.setup()
    captureFromUrl.mockResolvedValue({ title: 'Lentil Soup', ingredients: 'lentils', instructions: 'simmer' })
    await scanTheIndexPage(user)

    await user.click(screen.getByRole('button', { name: 'Show all links' }))
    expect(screen.getByText('About')).toBeInTheDocument()
    await user.click(screen.getByRole('checkbox', { name: /About/ }))
    expect(screen.getByRole('button', { name: 'Capture 2 Recipes' })).toBeEnabled()

    await user.click(screen.getByRole('button', { name: 'Only recipe links' }))
    expect(screen.getByRole('button', { name: 'Capture 1 Recipe' })).toBeEnabled()
    await user.click(screen.getByRole('button', { name: 'Capture 1 Recipe' }))

    await screen.findByText('Bulk Capture Complete')
    expect(captureFromUrl.mock.calls).toEqual([[{ url: 'https://blog.example/recipes/soup', tag_ids: [] }]])
  })

  it('lists every link when the page has no probable recipe link at all', async () => {
    const user = userEvent.setup()
    await scanTheIndexPage(user, { ...PAGE, links: PAGE.links.map(l => ({ ...l, likely_recipe: false, already_have: false })) })

    expect(screen.getByText('About')).toBeInTheDocument()
    expect(screen.getByText(/4 links shown/)).toBeInTheDocument()
    expect(screen.getByText('0 of 4 selected')).toBeInTheDocument()
  })
})
