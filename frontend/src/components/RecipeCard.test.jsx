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
import { describe, expect, it, vi } from 'vitest'
import { renderWithProviders } from '../test/render'
import RecipeCard from './RecipeCard'

vi.mock('../api/client')

const recipe = (overrides) => ({
  id: 1, title: 'Pasta', description: null, tags: [], image_pending: false,
  thumbnail_url: null, image_url: null, source_url: null, source_type: 'manual', source_originator: null,
  ...overrides,
})

describe('RecipeCard source bubble', () => {
  it('names the kind in its tooltip and the originator beside the icon', () => {
    renderWithProviders(<RecipeCard recipe={recipe({ source_type: 'email', source_originator: 'Serious Eats' })} />)

    const bubble = screen.getByLabelText('Source: Email: Serious Eats')
    expect(bubble).toHaveTextContent('Serious Eats')
    expect(bubble).toHaveAttribute('title', 'Email: Serious Eats')
    expect(bubble.querySelector('svg')).not.toBeNull()
  })

  it('shows a web recipe by its site, and the kind alone when nobody is named', () => {
    const { unmount } = renderWithProviders(
      <RecipeCard recipe={recipe({ source_type: 'web', source_url: 'https://www.177milkstreet.com/r', source_originator: '177 Milk Street' })} />,
    )
    expect(screen.getByLabelText('Source: Web: 177 Milk Street')).toHaveTextContent('177 Milk Street')
    unmount()

    renderWithProviders(<RecipeCard recipe={recipe({ source_type: 'image' })} />)
    expect(screen.getByLabelText('Source: Photo')).toHaveTextContent('Photo')
  })

  it.each([['manual', 'Manual'], ['file', 'File'], ['email', 'Email']])('shows a %s recipe with no originator as %s', (type, label) => {
    renderWithProviders(<RecipeCard recipe={recipe({ source_type: type })} />)

    expect(screen.getByLabelText(`Source: ${label}`)).toHaveTextContent(label)
  })
})
